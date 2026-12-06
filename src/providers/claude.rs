use crate::fs_util::{
    canonical_directory, data_size, human_size, normalize_text, operation_timeout, parse_timestamp,
};
use crate::models::{
    ActionResult, DataEntry, DiscoveryResult, ProviderCapabilities, ProviderKind, Session,
};
use crate::providers::{Provider, resolve_binary, resolve_home_root};
use chrono::{DateTime, Utc};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const DEFAULT_TITLE: &str = "（无名称或简介）";
const REFUSE_DEFAULT_DELETE: &str =
    "Claude Code 暂无官方单会话删除接口；可在数据视图使用项目级 purge，或加 --allow-local-delete";

const DATA_DESCRIPTIONS: &[(&str, (&str, &str))] = &[
    (
        "projects",
        (
            "Claude Code 按项目分组的本地会话目录。",
            "在数据视图按 Enter 进入后可对具体项目执行官方 purge，或按 d 跳转 Claude 会话列表。",
        ),
    ),
    (
        "settings.json",
        ("用户级 Claude Code 设置文件。", "删除会失去个人设置。"),
    ),
    (
        "todos",
        ("Claude Code 任务列表数据目录。", "删除会失去历史待办记录。"),
    ),
    (
        "plans",
        ("Claude Code 计划文件目录。", "删除会失去保存的计划文件。"),
    ),
    (
        "file-history",
        (
            "Claude Code 编辑前的文件历史快照目录。",
            "删除后无法通过 Claude 恢复旧文件版本；当前只读。",
        ),
    ),
    (
        "debug",
        (
            "Claude Code 调试日志目录。",
            "建议由 Claude Code 自行清理；当前只读。",
        ),
    ),
    (
        "plugins",
        (
            "已安装的 Claude Code 插件目录。",
            "删除可能使插件不可用。",
        ),
    ),
    (
        "skills",
        ("用户安装或创建的技能目录。", "删除会失去自定义技能。"),
    ),
    (
        "cache",
        (
            "Claude Code 本地缓存目录。",
            "删除影响未确认；当前只读。",
        ),
    ),
    (
        "history.jsonl",
        ("本地输入历史记录。", "删除会失去历史输入记录。"),
    ),
    (
        "shell-snapshots",
        ("会话使用的 shell 环境快照目录。", "删除影响未确认；当前只读。"),
    ),
    (
        "session-env",
        ("会话环境变量状态目录。", "删除影响未确认；当前只读。"),
    ),
];

fn lookup_data_description(name: &str) -> Option<(&'static str, &'static str)> {
    DATA_DESCRIPTIONS
        .iter()
        .find_map(|&(key, val)| if key == name { Some(val) } else { None })
}

#[derive(Default)]
struct ClaudeJsonlInfo {
    session_id: Option<String>,
    cwd: Option<String>,
    updated: Option<DateTime<Utc>>,
    title: Option<String>,
}

fn is_non_symlink_jsonl(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    !meta.file_type().is_symlink()
        && meta.is_file()
        && path.extension().and_then(|e| e.to_str()) == Some("jsonl")
}

fn extract_user_message_text(item: &Map<String, Value>) -> Option<String> {
    if item.get("isMeta").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let content = item.get("message")?.get("content")?;
    let raw = match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => {
            let parts: Vec<&str> = blocks
                .iter()
                .filter_map(|block| {
                    let obj = block.as_object()?;
                    if obj.get("type").and_then(Value::as_str) != Some("text") {
                        return None;
                    }
                    obj.get("text").and_then(Value::as_str)
                })
                .collect();
            parts.join(" ")
        }
        _ => return None,
    };
    let cleaned = normalize_text(&raw);
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

fn parse_claude_jsonl(path: &Path) -> ClaudeJsonlInfo {
    let Ok(file) = File::open(path) else {
        return ClaudeJsonlInfo::default();
    };
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    let mut session_id: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut latest: Option<DateTime<Utc>> = None;
    let mut latest_summary: Option<String> = None;
    let mut first_user: Option<String> = None;

    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let line = String::from_utf8_lossy(&buf);
        let Ok(Value::Object(item)) = serde_json::from_str::<Value>(&line) else {
            continue;
        };

        if session_id.is_none()
            && let Some(id) = item
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            session_id = Some(id.to_string());
        }

        if cwd.is_none()
            && let Some(dir) = item
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            cwd = Some(dir.to_string());
        }

        if let Some(ts) = item
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_timestamp)
            && latest.is_none_or(|cur| ts > cur)
        {
            latest = Some(ts);
        }

        match item.get("type").and_then(Value::as_str) {
            Some("summary") => {
                if let Some(summary) = item.get("summary").and_then(Value::as_str) {
                    let cleaned = normalize_text(summary);
                    if !cleaned.is_empty() {
                        latest_summary = Some(cleaned);
                    }
                }
            }
            Some("user") if first_user.is_none() => {
                first_user = extract_user_message_text(&item);
            }
            _ => {}
        }
    }

    ClaudeJsonlInfo {
        session_id,
        cwd,
        updated: latest,
        title: latest_summary.or(first_user),
    }
}

fn resolve_project_purge_target(proj_dir: &Path) -> Option<String> {
    let Ok(entries) = fs::read_dir(proj_dir) else {
        return None;
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| is_non_symlink_jsonl(p))
        .collect();
    paths.sort();

    for path in paths {
        let Ok(file) = File::open(&path) else {
            continue;
        };
        let mut reader = BufReader::new(file);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let line = String::from_utf8_lossy(&buf);
            let Ok(Value::Object(item)) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if let Some(cwd) = item
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && Path::new(s).is_absolute())
            {
                return Some(cwd.to_string());
            }
        }
    }
    None
}

fn describe_data_entry(
    root: &Path,
    path: &Path,
    kind: &str,
) -> (String, String, String, String, Option<String>) {
    let rel = path.strip_prefix(root).unwrap_or(path);
    let parts: Vec<String> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();

    if kind == "链接" {
        return (
            "符号链接；目标内容不计入本目录。".to_string(),
            "不会在 codu 中删除。".to_string(),
            "文件类型".to_string(),
            "只读".to_string(),
            None,
        );
    }

    let Some(name) = parts.first().map(String::as_str) else {
        return (
            "用途未确认。".to_string(),
            "删除影响未确认。".to_string(),
            "未确认".to_string(),
            "只读".to_string(),
            None,
        );
    };

    if parts.len() == 1 && name == "projects" {
        let (description, impact) = lookup_data_description(name).unwrap_or(("", ""));
        return (
            description.to_string(),
            impact.to_string(),
            "Claude 本地会话目录".to_string(),
            "会话".to_string(),
            None,
        );
    }

    if parts.len() == 1
        && let Some((description, impact)) = lookup_data_description(name)
    {
        return (
            description.to_string(),
            impact.to_string(),
            "Claude 本地目录结构".to_string(),
            "只读".to_string(),
            None,
        );
    }

    if parts.len() == 2 && name == "projects" && kind == "目录" {
        if let Some(cwd) = resolve_project_purge_target(path) {
            return (
                format!("Claude Code 项目会话目录（对应工作区：{cwd}）。"),
                "按 d 预览并确认后，将调用官方 claude purge 清理该项目会话。".to_string(),
                "从项目 .jsonl 中解析到的 cwd".to_string(),
                "清理".to_string(),
                Some(cwd),
            );
        }
        return (
            "Claude Code 项目会话目录（未能从 .jsonl 解析到有效 cwd）。".to_string(),
            "无法确定官方 purge 目标路径；当前只读。".to_string(),
            "Claude 本地目录结构".to_string(),
            "只读".to_string(),
            None,
        );
    }

    if parts.len() >= 2 && name == "projects" {
        return (
            "Claude Code 项目会话文件或子目录。".to_string(),
            "如需删除单个会话，请在会话视图开启 --allow-local-delete；或在上级目录使用官方 purge。"
                .to_string(),
            "Claude 本地目录结构".to_string(),
            "只读".to_string(),
            None,
        );
    }

    if lookup_data_description(name).is_some() {
        return (
            format!("位于 {name}/；具体文件用途未逐项确认。"),
            "删除影响未确认。".to_string(),
            "父目录用途".to_string(),
            "只读".to_string(),
            None,
        );
    }

    (
        "用途未确认。".to_string(),
        "删除影响未确认。".to_string(),
        "未确认".to_string(),
        "只读".to_string(),
        None,
    )
}

fn format_secs(dur: Duration) -> String {
    let secs = dur.as_secs_f64();
    if (secs - secs.round()).abs() < 1e-6 {
        format!("{}", secs.round() as u64)
    } else {
        format!("{secs:.2}")
    }
}

/// Provider for local Claude Code (`claude`) sessions and `$CLAUDE_HOME` data.
pub struct ClaudeProvider {
    root: PathBuf,
    bin: Option<PathBuf>,
    timeout: Duration,
}

impl ClaudeProvider {
    /// Construct a `ClaudeProvider` from environment variables (`CLAUDE_HOME`, `CLAUDE_BIN`, `CODU_TIMEOUT`).
    pub fn from_env() -> Self {
        Self {
            root: resolve_home_root("CLAUDE_HOME", &[".claude"]),
            bin: resolve_binary("CLAUDE_BIN", "claude"),
            timeout: operation_timeout(),
        }
    }

    /// Construct a `ClaudeProvider` with explicit configuration (primarily for testing).
    pub fn with_config(root: PathBuf, bin: Option<PathBuf>, timeout: Duration) -> Self {
        Self { root, bin, timeout }
    }

    fn run_claude_command(&self, args: &[&str]) -> ActionResult {
        let Some(ref bin) = self.bin else {
            return ActionResult {
                ok: false,
                detail: "找不到 claude 命令".to_string(),
            };
        };

        let mut child = match Command::new(bin)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(err) => {
                return ActionResult {
                    ok: false,
                    detail: err.to_string(),
                };
            }
        };

        let stdout_handle = child.stdout.take().map(|mut pipe| {
            thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = pipe.read_to_end(&mut buf);
                String::from_utf8_lossy(&buf).into_owned()
            })
        });
        let stderr_handle = child.stderr.take().map(|mut pipe| {
            thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = pipe.read_to_end(&mut buf);
                String::from_utf8_lossy(&buf).into_owned()
            })
        });

        let deadline = Instant::now() + self.timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        break None;
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return ActionResult {
                        ok: false,
                        detail: err.to_string(),
                    };
                }
            }
        };

        let stdout = stdout_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        let stderr = stderr_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();

        let Some(exit_status) = status else {
            return ActionResult {
                ok: false,
                detail: format!("Claude 操作在 {} 秒后超时", format_secs(self.timeout)),
            };
        };

        if exit_status.success() {
            let detail = if !stdout.trim().is_empty() {
                stdout.trim().to_string()
            } else {
                stderr.trim().to_string()
            };
            ActionResult { ok: true, detail }
        } else {
            let detail = if !stderr.trim().is_empty() {
                stderr.trim().to_string()
            } else if !stdout.trim().is_empty() {
                stdout.trim().to_string()
            } else {
                format!("claude 返回状态码 {}", exit_status.code().unwrap_or(-1))
            };
            ActionResult { ok: false, detail }
        }
    }
}

impl Provider for ClaudeProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Claude
    }

    fn label(&self) -> &'static str {
        ProviderKind::Claude.label()
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            can_archive: false,
            can_delete_official: false,
            can_delete_local: true,
            can_resume: true,
            can_purge_project: true,
        }
    }

    fn root_dir(&self) -> PathBuf {
        self.root.clone()
    }

    fn discover_sessions(
        &self,
        directory: Option<&Path>,
        progress: &dyn Fn(String),
    ) -> DiscoveryResult {
        let canon_dir = directory.map(canonical_directory);
        let dir_ref = canon_dir.as_deref();
        let projects_dir = self.root.join("projects");

        let Ok(project_entries) = fs::read_dir(&projects_dir) else {
            return DiscoveryResult {
                sessions: Vec::new(),
                fallback_note: None,
            };
        };

        let mut rows: HashMap<String, Session> = HashMap::new();
        let mut checked: usize = 0;

        for proj_res in project_entries {
            let Ok(proj_entry) = proj_res else {
                continue;
            };
            let proj_dir = proj_entry.path();
            let Ok(proj_meta) = fs::symlink_metadata(&proj_dir) else {
                continue;
            };
            if proj_meta.file_type().is_symlink() || !proj_meta.is_dir() {
                continue;
            }

            let Ok(file_entries) = fs::read_dir(&proj_dir) else {
                continue;
            };

            for file_res in file_entries {
                let Ok(file_entry) = file_res else {
                    continue;
                };
                let file_path = file_entry.path();
                let Ok(file_meta) = fs::symlink_metadata(&file_path) else {
                    continue;
                };
                if file_meta.file_type().is_symlink()
                    || !file_meta.is_file()
                    || file_path.extension().and_then(|e| e.to_str()) != Some("jsonl")
                {
                    continue;
                }

                checked += 1;
                progress(format!("正在扫描 Claude Code projects/，已检查 {checked} 个会话"));

                let info = parse_claude_jsonl(&file_path);
                let session_id = info
                    .session_id
                    .or_else(|| {
                        file_path
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string)
                    })
                    .unwrap_or_default();
                if session_id.is_empty() {
                    continue;
                }

                let cwd = info.cwd.unwrap_or_default();
                if let Some(target_dir) = dir_ref
                    && (cwd.is_empty() || canonical_directory(Path::new(&cwd)) != target_dir)
                {
                    continue;
                }

                let updated = info
                    .updated
                    .or_else(|| file_meta.modified().ok().map(DateTime::<Utc>::from))
                    .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).unwrap());

                let candidate = Session {
                    source: ProviderKind::Claude,
                    updated,
                    state: "local".to_string(),
                    status: "unknown".to_string(),
                    session_id: session_id.clone(),
                    size_bytes: Some(file_meta.len()),
                    size_error: None,
                    title: info.title.unwrap_or_else(|| DEFAULT_TITLE.to_string()),
                    cwd,
                    path: Some(file_path),
                };

                let replace = rows
                    .get(&session_id)
                    .is_none_or(|existing| candidate.updated > existing.updated);
                if replace {
                    rows.insert(session_id, candidate);
                }
            }
        }

        let mut sessions: Vec<Session> = rows.into_values().collect();
        sessions.sort_by_key(|s| std::cmp::Reverse(s.updated));
        DiscoveryResult {
            sessions,
            fallback_note: None,
        }
    }

    fn delete_session(&self, session: &Session, allow_local_delete: bool) -> ActionResult {
        if !allow_local_delete {
            return ActionResult {
                ok: false,
                detail: REFUSE_DEFAULT_DELETE.to_string(),
            };
        }

        let Some(ref path) = session.path else {
            return ActionResult {
                ok: false,
                detail: "会话缺少本地文件路径".to_string(),
            };
        };

        if path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
            || path
                .to_string_lossy()
                .split(['/', '\\'])
                .any(|seg| seg == "." || seg == "..")
        {
            return ActionResult {
                ok: false,
                detail: "目标路径包含非法相对组件，拒绝删除".to_string(),
            };
        }

        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            return ActionResult {
                ok: false,
                detail: "目标不是 .jsonl 会话文件，拒绝删除".to_string(),
            };
        }

        let Some(file_name) = path.file_name() else {
            return ActionResult {
                ok: false,
                detail: "目标路径不在 Claude projects/<proj>/ 目录内，拒绝删除".to_string(),
            };
        };
        let Some(proj_dir) = path.parent() else {
            return ActionResult {
                ok: false,
                detail: "目标路径不在 Claude projects/<proj>/ 目录内，拒绝删除".to_string(),
            };
        };
        let Some(proj_name) = proj_dir.file_name() else {
            return ActionResult {
                ok: false,
                detail: "目标路径不在 Claude projects/<proj>/ 目录内，拒绝删除".to_string(),
            };
        };

        let Ok(expected_projects) = self.root.join("projects").canonicalize() else {
            return ActionResult {
                ok: false,
                detail: "无法解析 Claude projects 目录".to_string(),
            };
        };

        let actual_projects = proj_dir.parent().and_then(|p| p.canonicalize().ok());
        if actual_projects.as_ref() != Some(&expected_projects) {
            return ActionResult {
                ok: false,
                detail: "目标路径不在 Claude projects/<proj>/ 目录内，拒绝删除".to_string(),
            };
        }

        let expected_proj_dir = expected_projects.join(proj_name);
        let proj_is_real_dir = fs::symlink_metadata(&expected_proj_dir)
            .ok()
            .is_some_and(|m| !m.file_type().is_symlink() && m.is_dir());
        let resolved_proj_parent = expected_proj_dir
            .canonicalize()
            .ok()
            .and_then(|c| c.parent().map(Path::to_path_buf));

        if !proj_is_real_dir || resolved_proj_parent.as_ref() != Some(&expected_projects) {
            return ActionResult {
                ok: false,
                detail: "目标路径不在 Claude projects/<proj>/ 目录内，拒绝删除".to_string(),
            };
        }

        let target = expected_proj_dir.join(file_name);
        let meta = match fs::symlink_metadata(&target) {
            Ok(meta) => meta,
            Err(err) => {
                return ActionResult {
                    ok: false,
                    detail: format!("无法读取会话文件：{err}"),
                };
            }
        };

        if meta.file_type().is_symlink() {
            return ActionResult {
                ok: false,
                detail: "拒绝删除符号链接".to_string(),
            };
        }
        if !meta.is_file() {
            return ActionResult {
                ok: false,
                detail: "目标不是普通文件，拒绝删除".to_string(),
            };
        }

        let resolved_projects = target
            .canonicalize()
            .ok()
            .and_then(|c| c.parent().and_then(|p| p.parent()).map(Path::to_path_buf));

        if resolved_projects.as_ref() != Some(&expected_projects) {
            return ActionResult {
                ok: false,
                detail: "目标路径不在 Claude projects/<proj>/ 目录内，拒绝删除".to_string(),
            };
        }

        match fs::remove_file(&target) {
            Ok(()) => ActionResult {
                ok: true,
                detail: String::new(),
            },
            Err(err) => ActionResult {
                ok: false,
                detail: err.to_string(),
            },
        }
    }

    fn toggle_archive(&self, _session: &Session) -> ActionResult {
        ActionResult {
            ok: false,
            detail: "Claude Code 不支持归档或取消归档会话".to_string(),
        }
    }

    fn resume_command(&self, session: &Session) -> Result<Vec<String>, String> {
        let Some(ref bin) = self.bin else {
            return Err("找不到 claude 命令".to_string());
        };
        Ok(vec![
            bin.to_string_lossy().into_owned(),
            "--resume".to_string(),
            session.session_id.clone(),
        ])
    }

    fn list_data_entries(&self, directory: &Path) -> std::io::Result<Vec<DataEntry>> {
        let mut entries = Vec::new();
        let mut seen: HashSet<(u64, u64)> = HashSet::new();

        for child in fs::read_dir(directory)? {
            let Ok(child) = child else {
                continue;
            };
            let path = child.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            let kind: &'static str = if meta.file_type().is_symlink() {
                "链接"
            } else if meta.is_dir() {
                "目录"
            } else {
                "文件"
            };
            let (description, impact, basis, action, purge_target) =
                describe_data_entry(&self.root, &path, kind);
            let (size_bytes, complete) = data_size(&path, &mut seen);
            let updated = meta
                .modified()
                .map(DateTime::<Utc>::from)
                .unwrap_or_else(|_| DateTime::<Utc>::from_timestamp(0, 0).unwrap());

            entries.push(DataEntry {
                source: ProviderKind::Claude,
                path,
                kind,
                size_bytes,
                updated,
                description,
                impact,
                basis,
                action: if complete { action } else { "只读".to_string() },
                complete,
                purge_target,
            });
        }

        Ok(entries)
    }

    fn data_advice(&self, entries: &[DataEntry]) -> Vec<String> {
        let by_name: HashMap<String, &DataEntry> = entries
            .iter()
            .filter_map(|entry| {
                entry
                    .path
                    .file_name()
                    .map(|n| (n.to_string_lossy().into_owned(), entry))
            })
            .collect();

        let projects = by_name.get("projects").map(|e| e.size_bytes).unwrap_or(0);
        let file_history = by_name
            .get("file-history")
            .map(|e| e.size_bytes)
            .unwrap_or(0);
        let debug = by_name.get("debug").map(|e| e.size_bytes).unwrap_or(0);
        let cache = by_name.get("cache").map(|e| e.size_bytes).unwrap_or(0);

        vec![
            format!(
                "项目会话 projects/ {}：按 Enter 进入后可对项目执行官方 claude purge，或按 d 跳转 Claude 会话列表。",
                human_size(Some(projects))
            ),
            format!(
                "历史快照 file-history/ {}、调试日志 debug/ {}、缓存 cache/ {}：当前在 codu 中只读。",
                human_size(Some(file_history)),
                human_size(Some(debug)),
                human_size(Some(cache))
            ),
            "Claude Code 暂无官方单会话删除接口；除项目级 purge 外，如需删除单个 .jsonl 请加 --allow-local-delete。"
                .to_string(),
        ]
    }

    fn purge_project(&self, target_path: &str, dry_run: bool) -> ActionResult {
        let trimmed = target_path.trim();
        if trimmed.is_empty() || trimmed.starts_with('-') || !Path::new(trimmed).is_absolute() {
            return ActionResult {
                ok: false,
                detail: "缺少可清理的项目路径或路径无效".to_string(),
            };
        }
        let flag = if dry_run { "--dry-run" } else { "--yes" };
        self.run_claude_command(&["purge", flag, trimmed])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;
    use tempfile::TempDir;

    fn noop_progress(_msg: String) {}

    fn make_session(id: &str, path: Option<PathBuf>) -> Session {
        Session {
            source: ProviderKind::Claude,
            updated: DateTime::<Utc>::from_timestamp(100, 0).unwrap(),
            state: "local".to_string(),
            status: "unknown".to_string(),
            session_id: id.to_string(),
            size_bytes: Some(128),
            size_error: None,
            title: "title".to_string(),
            cwd: String::new(),
            path,
        }
    }

    #[test]
    fn test_claude_discovers_projects_summary_and_block_content() {
        let missing_root = TempDir::new().unwrap();
        let missing_provider = ClaudeProvider::with_config(
            missing_root.path().join("nonexistent"),
            None,
            Duration::from_secs(5),
        );
        let empty = missing_provider.discover_sessions(None, &noop_progress);
        assert!(empty.sessions.is_empty());
        assert!(empty.fallback_note.is_none());

        let root = TempDir::new().unwrap();
        let projects = root.path().join("projects");
        let proj_a = projects.join("-Users-test-proj-a");
        let proj_b = projects.join("-Users-test-proj-b");
        fs::create_dir_all(&proj_a).unwrap();
        fs::create_dir_all(&proj_b).unwrap();

        let repo_a = TempDir::new().unwrap();
        let repo_b = TempDir::new().unwrap();
        let repo_a_str = repo_a.path().to_string_lossy().into_owned();
        let repo_b_str = repo_b.path().to_string_lossy().into_owned();

        // Session 1: malformed + non-UTF8 lines, isMeta user skipped, block-array user content,
        // and multiple summaries where latest summary takes priority.
        let s1_file = proj_a.join("file-stem-1.jsonl");
        let mut f1 = File::create(&s1_file).unwrap();
        f1.write_all(b"\xff\xfe{not valid json\n").unwrap();
        writeln!(
            f1,
            "{}",
            json!({
                "type": "user",
                "isMeta": true,
                "sessionId": "sess-1",
                "cwd": repo_a_str,
                "timestamp": "2026-12-06T01:00:00Z",
                "message": { "role": "user", "content": "Caveat: meta injected message" }
            })
        )
        .unwrap();
        writeln!(
            f1,
            "{}",
            json!({
                "type": "user",
                "sessionId": "sess-1",
                "timestamp": "2026-12-06T01:01:00Z",
                "message": {
                    "role": "user",
                    "content": [
                        { "type": "tool_result", "content": "ignore tool" },
                        { "type": "text", "text": "User prompt" }
                    ]
                }
            })
        )
        .unwrap();
        writeln!(
            f1,
            "{}",
            json!({
                "type": "summary",
                "summary": "Earlier summary",
                "timestamp": "2026-12-06T01:02:00Z"
            })
        )
        .unwrap();
        writeln!(
            f1,
            "{}",
            json!({
                "type": "summary",
                "summary": "  Latest   summary  title ",
                "timestamp": "2026-12-06T01:05:00Z"
            })
        )
        .unwrap();

        // Duplicate sessionId for sess-1 with an OLDER timestamp -> must NOT overwrite newer one.
        let s1_older = proj_a.join("file-stem-1-old.jsonl");
        fs::write(
            &s1_older,
            format!(
                "{}\n",
                json!({
                    "type": "user",
                    "sessionId": "sess-1",
                    "cwd": repo_a_str,
                    "timestamp": "2026-12-05T23:00:00Z",
                    "message": { "role": "user", "content": "Stale duplicate" }
                })
            ),
        )
        .unwrap();

        // Session 2: block-array user message without summary, isMeta: false.
        let s2_file = proj_b.join("sess-2-raw.jsonl");
        fs::write(
            &s2_file,
            format!(
                "{}\n{}\n",
                json!({
                    "type": "user",
                    "isMeta": true,
                    "sessionId": "sess-2",
                    "cwd": repo_b_str,
                    "timestamp": "2026-12-06T02:00:00Z",
                    "message": { "content": "Should be skipped" }
                }),
                json!({
                    "type": "user",
                    "isMeta": false,
                    "sessionId": "sess-2",
                    "cwd": repo_b_str,
                    "timestamp": "2026-12-06T02:01:00Z",
                    "message": {
                        "content": [
                            { "type": "text", "text": "  Fix\nblock " },
                            { "type": "text", "text": "content  " }
                        ]
                    }
                })
            ),
        )
        .unwrap();

        // Session 3: plain string user content, missing sessionId -> falls back to file stem, no cwd.
        let s3_file = proj_b.join("fallback-stem-3.jsonl");
        fs::write(
            &s3_file,
            format!(
                "{}\n",
                json!({
                    "type": "user",
                    "timestamp": "2026-12-06T03:00:00Z",
                    "message": { "content": "  Plain  string   prompt " }
                })
            ),
        )
        .unwrap();

        // Session 4: empty/only-bad-lines -> fallback title, file stem id, mtime updated.
        let s4_file = proj_b.join("empty-session-4.jsonl");
        fs::write(&s4_file, "{bad json\n").unwrap();

        // Ignored files/dirs: stray file in projects/, non-jsonl file, nested dir, symlinked file/dir.
        fs::write(projects.join("stray.jsonl"), b"{}").unwrap();
        fs::write(proj_a.join("notes.txt"), b"ignore").unwrap();
        fs::create_dir_all(proj_a.join("subagents")).unwrap();
        fs::write(proj_a.join("subagents/nested.jsonl"), b"{}").unwrap();
        #[cfg(unix)]
        {
            let outside = TempDir::new().unwrap();
            let outside_jsonl = outside.path().join("outside.jsonl");
            fs::write(&outside_jsonl, b"{}").unwrap();
            std::os::unix::fs::symlink(outside.path(), projects.join("symlink-proj")).unwrap();
            std::os::unix::fs::symlink(&outside_jsonl, proj_a.join("linked.jsonl")).unwrap();
        }

        let provider = ClaudeProvider::with_config(
            root.path().to_path_buf(),
            None,
            Duration::from_secs(5),
        );
        let result = provider.discover_sessions(None, &noop_progress);
        assert!(result.fallback_note.is_none());
        assert_eq!(result.sessions.len(), 4);

        let by_id: HashMap<&str, &Session> = result
            .sessions
            .iter()
            .map(|s| (s.session_id.as_str(), s))
            .collect();

        let s1 = by_id.get("sess-1").unwrap();
        assert_eq!(s1.source, ProviderKind::Claude);
        assert_eq!(s1.state, "local");
        assert_eq!(s1.status, "unknown");
        assert_eq!(s1.title, "Latest summary title");
        assert_eq!(s1.cwd, repo_a_str);
        assert_eq!(s1.path.as_deref(), Some(s1_file.as_path()));
        assert_eq!(s1.size_bytes, Some(fs::metadata(&s1_file).unwrap().len()));
        assert_eq!(
            s1.updated,
            DateTime::parse_from_rfc3339("2026-12-06T01:05:00Z")
                .unwrap()
                .with_timezone(&Utc)
        );

        let s2 = by_id.get("sess-2").unwrap();
        assert_eq!(s2.title, "Fix block content");
        assert_eq!(s2.cwd, repo_b_str);

        let s3 = by_id.get("fallback-stem-3").unwrap();
        assert_eq!(s3.title, "Plain string prompt");
        assert_eq!(s3.cwd, "");

        let s4 = by_id.get("empty-session-4").unwrap();
        assert_eq!(s4.title, "（无名称或简介）");
        assert_eq!(s4.cwd, "");

        // Directory filter matches repo_a exactly and excludes empty-cwd sessions.
        let filtered = provider.discover_sessions(Some(repo_a.path()), &noop_progress);
        assert_eq!(filtered.sessions.len(), 1);
        assert_eq!(filtered.sessions[0].session_id, "sess-1");
    }

    #[test]
    fn test_claude_delete_default_readonly_and_opt_in_containment() {
        let root = TempDir::new().unwrap();
        let projects = root.path().join("projects");
        let proj = projects.join("-Users-test-repo");
        fs::create_dir_all(&proj).unwrap();

        let valid_jsonl = proj.join("sess-valid.jsonl");
        fs::write(&valid_jsonl, b"{\"sessionId\":\"sess-valid\"}\n").unwrap();

        let provider = ClaudeProvider::with_config(
            root.path().to_path_buf(),
            Some(PathBuf::from("/usr/local/bin/claude")),
            Duration::from_secs(5),
        );

        let caps = provider.capabilities();
        assert!(!caps.can_archive);
        assert!(!caps.can_delete_official);
        assert!(caps.can_delete_local);
        assert!(caps.can_resume);
        assert!(caps.can_purge_project);

        let valid_session = make_session("sess-valid", Some(valid_jsonl.clone()));
        assert_eq!(
            provider.resume_command(&valid_session).unwrap(),
            vec![
                "/usr/local/bin/claude".to_string(),
                "--resume".to_string(),
                "sess-valid".to_string(),
            ]
        );
        assert!(!provider.toggle_archive(&valid_session).ok);

        // Default allow_local_delete = false refuses without deleting.
        let denied = provider.delete_session(&valid_session, false);
        assert!(!denied.ok);
        assert_eq!(denied.detail, REFUSE_DEFAULT_DELETE);
        assert!(valid_jsonl.exists());

        // File directly under projects/ (not inside projects/<proj>/) must be refused.
        let direct_in_projects = projects.join("direct.jsonl");
        fs::write(&direct_in_projects, b"{}").unwrap();
        assert!(
            !provider
                .delete_session(
                    &make_session("direct", Some(direct_in_projects.clone())),
                    true
                )
                .ok
        );
        assert!(direct_in_projects.exists());

        // File in sibling dir under root/ must be refused.
        let todos = root.path().join("todos");
        fs::create_dir_all(&todos).unwrap();
        let sibling_file = todos.join("other.jsonl");
        fs::write(&sibling_file, b"{}").unwrap();
        assert!(
            !provider
                .delete_session(&make_session("other", Some(sibling_file.clone())), true)
                .ok
        );
        assert!(sibling_file.exists());

        // Path traversal escaping projects/ must be refused.
        let outside_file = root.path().join("outside.jsonl");
        fs::write(&outside_file, b"{}").unwrap();
        let traversal = proj.join("..").join("..").join("outside.jsonl");
        assert!(
            !provider
                .delete_session(&make_session("escape", Some(traversal)), true)
                .ok
        );
        assert!(outside_file.exists());

        // Non-.jsonl file inside projects/<proj>/ must be refused.
        let non_jsonl = proj.join("notes.txt");
        fs::write(&non_jsonl, b"keep").unwrap();
        assert!(
            !provider
                .delete_session(&make_session("notes", Some(non_jsonl.clone())), true)
                .ok
        );
        assert!(non_jsonl.exists());

        // Symlinked .jsonl and symlinked project dir must both be refused without deleting targets.
        #[cfg(unix)]
        {
            let outside_dir = TempDir::new().unwrap();
            let target_file = outside_dir.path().join("real.jsonl");
            fs::write(&target_file, b"important").unwrap();

            let symlink_file = proj.join("linked.jsonl");
            std::os::unix::fs::symlink(&target_file, &symlink_file).unwrap();
            assert!(
                !provider
                    .delete_session(&make_session("linked", Some(symlink_file.clone())), true)
                    .ok
            );
            assert!(symlink_file.symlink_metadata().is_ok());
            assert!(target_file.exists());

            let symlink_proj = projects.join("linked-proj");
            std::os::unix::fs::symlink(outside_dir.path(), &symlink_proj).unwrap();
            let file_via_symlink_proj = symlink_proj.join("real.jsonl");
            assert!(
                !provider
                    .delete_session(&make_session("real", Some(file_via_symlink_proj)), true)
                    .ok
            );
            assert!(target_file.exists());

            // Trailing slash on symlinked file must still be refused as symlink/non-file.
            let trailing_slash = PathBuf::from(format!("{}/", symlink_file.display()));
            assert!(
                !provider
                    .delete_session(&make_session("linked-slash", Some(trailing_slash)), true)
                    .ok
            );
            assert!(symlink_file.symlink_metadata().is_ok());
            assert!(target_file.exists());
        }

        // CurDir component inside path must be refused.
        let dot_path = PathBuf::from(format!("{}/./valid.jsonl", proj.display()));
        assert!(
            !provider
                .delete_session(&make_session("dot", Some(dot_path)), true)
                .ok
        );
        assert!(valid_jsonl.exists());

        // Valid projects/<proj>/<id>.jsonl is deleted when allow_local_delete = true.
        let deleted = provider.delete_session(&valid_session, true);
        assert!(deleted.ok, "expected delete ok, got: {}", deleted.detail);
        assert!(!valid_jsonl.exists());
    }

    #[test]
    fn test_claude_data_view_purge_target_and_dry_run_command() {
        let root = TempDir::new().unwrap();
        let projects = root.path().join("projects");
        let proj_with_cwd = projects.join("-Users-test-app");
        let proj_without_cwd = projects.join("-Users-test-nocwd");
        let proj_flag_cwd = projects.join("-Users-test-flagcwd");
        fs::create_dir_all(&proj_with_cwd).unwrap();
        fs::create_dir_all(&proj_without_cwd).unwrap();
        fs::create_dir_all(&proj_flag_cwd).unwrap();
        fs::create_dir_all(root.path().join("file-history")).unwrap();
        fs::create_dir_all(root.path().join("debug")).unwrap();
        fs::create_dir_all(root.path().join("cache")).unwrap();
        fs::write(root.path().join("settings.json"), b"{}").unwrap();

        fs::write(
            proj_with_cwd.join("s1.jsonl"),
            format!(
                "{{bad json\n{}\n",
                json!({ "sessionId": "s1", "cwd": "/tmp/my-repo" })
            ),
        )
        .unwrap();
        fs::write(
            proj_without_cwd.join("s2.jsonl"),
            format!("{}\n", json!({ "sessionId": "s2" })),
        )
        .unwrap();
        fs::write(
            proj_flag_cwd.join("s3.jsonl"),
            format!(
                "{}\n{}\n",
                json!({ "sessionId": "s3", "cwd": "--help" }),
                json!({ "sessionId": "s4", "cwd": "relative/repo" })
            ),
        )
        .unwrap();

        let provider_no_bin = ClaudeProvider::with_config(
            root.path().to_path_buf(),
            None,
            Duration::from_secs(5),
        );

        let top_entries = provider_no_bin.list_data_entries(root.path()).unwrap();
        let top_by_name: HashMap<String, &DataEntry> = top_entries
            .iter()
            .filter_map(|e| {
                e.path
                    .file_name()
                    .map(|n| (n.to_string_lossy().into_owned(), e))
            })
            .collect();
        assert_eq!(top_by_name["projects"].action, "会话");
        assert_eq!(top_by_name["projects"].source, ProviderKind::Claude);
        assert_eq!(top_by_name["settings.json"].action, "只读");
        assert_eq!(top_by_name["file-history"].action, "只读");
        assert_eq!(top_by_name["debug"].action, "只读");
        assert_eq!(top_by_name["cache"].action, "只读");

        let advice = provider_no_bin.data_advice(&top_entries);
        assert!(!advice.is_empty());
        assert!(advice.iter().any(|line| line.contains("projects/")));

        let proj_entries = provider_no_bin.list_data_entries(&projects).unwrap();
        let proj_by_name: HashMap<String, &DataEntry> = proj_entries
            .iter()
            .filter_map(|e| {
                e.path
                    .file_name()
                    .map(|n| (n.to_string_lossy().into_owned(), e))
            })
            .collect();
        assert_eq!(proj_by_name["-Users-test-app"].action, "清理");
        assert_eq!(
            proj_by_name["-Users-test-app"].purge_target.as_deref(),
            Some("/tmp/my-repo")
        );
        assert_eq!(proj_by_name["-Users-test-nocwd"].action, "只读");
        assert_eq!(proj_by_name["-Users-test-nocwd"].purge_target, None);
        assert_eq!(proj_by_name["-Users-test-flagcwd"].action, "只读");
        assert_eq!(proj_by_name["-Users-test-flagcwd"].purge_target, None);

        assert!(!provider_no_bin.purge_project("/tmp/my-repo", true).ok);
        assert!(!provider_no_bin.purge_project("   ", true).ok);
        assert!(!provider_no_bin.purge_project("--help", true).ok);
        assert!(!provider_no_bin.purge_project("relative/repo", true).ok);
        assert!(provider_no_bin.resume_command(&make_session("s1", None)).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let log_file = root.path().join("claude_calls.log");
            let fake_cli = root.path().join("fake-claude.sh");
            let script = format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$*\" >> {log:?}\n\
                 if [ \"$2\" = \"--dry-run\" ] && [ \"$3\" = \"/tmp/fail-repo\" ]; then\n\
                   echo \"dry-run error: unsupported\" >&2\n\
                   exit 2\n\
                 fi\n\
                 if [ \"$2\" = \"--dry-run\" ]; then\n\
                   echo \"Would purge 3 sessions for $3\"\n\
                   exit 0\n\
                 fi\n\
                 if [ \"$2\" = \"--yes\" ]; then\n\
                   echo \"Purged 3 sessions for $3\"\n\
                   exit 0\n\
                 fi\n\
                 exit 1\n",
                log = log_file.to_string_lossy(),
            );
            fs::write(&fake_cli, script).unwrap();
            let mut perms = fs::metadata(&fake_cli).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&fake_cli, perms).unwrap();

            let provider = ClaudeProvider::with_config(
                root.path().to_path_buf(),
                Some(fake_cli),
                Duration::from_secs(5),
            );

            let dry_res = provider.purge_project("/tmp/my-repo", true);
            assert!(dry_res.ok, "dry-run failed: {}", dry_res.detail);
            assert!(dry_res.detail.contains("Would purge 3 sessions for /tmp/my-repo"));

            let exec_res = provider.purge_project("/tmp/my-repo", false);
            assert!(exec_res.ok, "purge --yes failed: {}", exec_res.detail);
            assert!(exec_res.detail.contains("Purged 3 sessions for /tmp/my-repo"));

            let failed_dry = provider.purge_project("/tmp/fail-repo", true);
            assert!(!failed_dry.ok);
            assert!(failed_dry.detail.contains("dry-run error: unsupported"));

            assert!(!provider.purge_project("--help", true).ok);
            assert!(!provider.purge_project("relative/repo", false).ok);

            let logged = fs::read_to_string(&log_file).unwrap();
            let lines: Vec<&str> = logged.lines().collect();
            assert_eq!(
                lines,
                vec![
                    "purge --dry-run /tmp/my-repo",
                    "purge --yes /tmp/my-repo",
                    "purge --dry-run /tmp/fail-repo",
                ]
            );
        }
    }
}
