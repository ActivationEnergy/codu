use crate::fs_util::{canonical_directory, data_size, human_size, normalize_text, parse_timestamp};
use crate::models::{
    ActionResult, DataEntry, DiscoveryResult, ProviderCapabilities, ProviderKind, Session,
};
use crate::providers::{Provider, resolve_binary, resolve_home_root};
use chrono::{DateTime, Utc};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Component, Path, PathBuf};

const DEFAULT_TITLE: &str = "（无名称或简介）";
const REFUSE_DEFAULT_DELETE: &str =
    "AGY 暂无官方删除接口；如需本地删除请使用 --allow-local-delete";

const DATA_DESCRIPTIONS: &[(&str, (&str, &str))] = &[
    (
        "brain",
        (
            "AGY 本地会话目录（包含对话记录、产物与系统日志）。",
            "默认只读；开启 --allow-local-delete 后可在会话视图删除单个会话。",
        ),
    ),
    (
        "settings.json",
        ("用户级 AGY 设置文件。", "删除会失去个人设置。"),
    ),
    (
        "mcp",
        (
            "MCP 服务器配置与工具 schema 目录。",
            "删除会影响已配置的 MCP 工具。",
        ),
    ),
    (
        "skills",
        ("用户安装或创建的技能目录。", "删除会失去自定义技能。"),
    ),
    (
        "plugins",
        ("已安装的 AGY 插件目录。", "删除可能使插件不可用。"),
    ),
    (
        "logs",
        (
            "AGY 运行日志目录。",
            "建议由 AGY 自行管理；当前只读。",
        ),
    ),
    (
        "conversations",
        (
            "AGY 对话索引或元数据。",
            "直接删除可能破坏本地状态。",
        ),
    ),
    (
        "implicit",
        ("AGY 隐式上下文或缓存目录。", "删除影响未确认。"),
    ),
    (
        "knowledge",
        (
            "AGY 知识库或记忆条目目录。",
            "删除会失去已保存的知识条目。",
        ),
    ),
    (
        "code_tracker",
        ("AGY 代码跟踪与工作区索引数据。", "删除影响未确认。"),
    ),
];

fn lookup_data_description(name: &str) -> Option<(&'static str, &'static str)> {
    DATA_DESCRIPTIONS
        .iter()
        .find_map(|&(key, val)| if key == name { Some(val) } else { None })
}

fn describe_data_entry(root: &Path, path: &Path, kind: &str) -> (String, String, String, String) {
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
        );
    }

    let Some(name) = parts.first().map(String::as_str) else {
        return (
            "用途未确认。".to_string(),
            "删除影响未确认。".to_string(),
            "未确认".to_string(),
            "只读".to_string(),
        );
    };

    if parts.len() == 1 && name == "brain" {
        let (description, impact) = lookup_data_description(name).unwrap_or(("", ""));
        return (
            description.to_string(),
            impact.to_string(),
            "AGY 本地会话目录".to_string(),
            "会话".to_string(),
        );
    }

    if parts.len() == 1
        && let Some((description, impact)) = lookup_data_description(name)
    {
        return (
            description.to_string(),
            impact.to_string(),
            "AGY 本地目录结构".to_string(),
            "只读".to_string(),
        );
    }

    if parts.len() >= 2 && name == "brain" {
        if parts.len() == 2 && kind == "目录" {
            return (
                "单个 AGY 会话目录（brain/<uuid>）。".to_string(),
                "默认只读；开启 --allow-local-delete 后可在会话视图删除。".to_string(),
                "AGY 本地目录结构".to_string(),
                "只读".to_string(),
            );
        }
        return (
            "AGY 会话目录内部文件或产物。".to_string(),
            "请勿单独删除内部文件，以免损坏会话记录。".to_string(),
            "AGY 本地目录结构".to_string(),
            "只读".to_string(),
        );
    }

    if lookup_data_description(name).is_some() {
        return (
            format!("位于 {name}/；具体文件用途未逐项确认。"),
            "删除影响未确认。".to_string(),
            "父目录用途".to_string(),
            "只读".to_string(),
        );
    }

    (
        "用途未确认。".to_string(),
        "删除影响未确认。".to_string(),
        "未确认".to_string(),
        "只读".to_string(),
    )
}

#[derive(Default)]
struct TranscriptInfo {
    title: Option<String>,
    updated: Option<DateTime<Utc>>,
    cwd: Option<String>,
}

fn clean_user_content(raw: &str) -> String {
    let inner = if let Some(start) = raw.find("<USER_REQUEST>") {
        let after_open = &raw[start + "<USER_REQUEST>".len()..];
        if let Some(end) = after_open.find("</USER_REQUEST>") {
            &after_open[..end]
        } else {
            after_open
        }
    } else {
        raw
    };
    normalize_text(inner)
}

fn valid_existing_dir(candidate: &str) -> Option<String> {
    let trimmed = candidate
        .trim()
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '`'));
    if trimmed.is_empty() {
        return None;
    }
    let path = Path::new(trimmed);
    if !path.is_absolute() || path.parent().is_none() {
        return None;
    }
    if path.is_dir() {
        Some(trimmed.to_string())
    } else {
        None
    }
}

fn extract_after_label<'a>(line: &'a str, prefixes: &[&str]) -> Option<&'a str> {
    let trimmed = line.trim();
    for prefix in prefixes {
        if trimmed
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
        {
            return Some(trimmed[prefix.len()..].trim());
        }
    }
    None
}

fn extract_cwd_from_content(content: &str) -> Option<String> {
    for line in content.lines() {
        if let Some(rest) = extract_after_label(
            line,
            &[
                "command working directory:",
                "working directory:",
                "cwd:",
            ],
        ) && let Some(dir) = valid_existing_dir(rest)
        {
            return Some(dir);
        }
    }

    let mut in_active_workspaces = false;
    for line in content.lines() {
        let trimmed = line.trim();
        let lower = trimmed.to_lowercase();
        if lower == "active workspaces:" {
            in_active_workspaces = true;
            continue;
        }
        if in_active_workspaces {
            if let Some(item) = trimmed.strip_prefix("- ") {
                if let Some(dir) = valid_existing_dir(item) {
                    return Some(dir);
                }
                continue;
            }
            if !trimmed.is_empty() {
                in_active_workspaces = false;
            }
        }
        if let Some(rest) = extract_after_label(trimmed, &["workspace:"])
            && let Some(dir) = valid_existing_dir(rest)
        {
            return Some(dir);
        }
    }

    None
}

fn extract_cwd_from_item(item: &Map<String, Value>) -> Option<String> {
    for key in ["cwd", "working_directory", "workspace", "workspace_root"] {
        if let Some(raw) = item.get(key).and_then(Value::as_str)
            && let Some(dir) = valid_existing_dir(raw)
        {
            return Some(dir);
        }
    }
    for key in ["active_workspaces", "workspaces"] {
        if let Some(Value::Array(items)) = item.get(key) {
            for entry in items {
                if let Some(raw) = entry.as_str()
                    && let Some(dir) = valid_existing_dir(raw)
                {
                    return Some(dir);
                }
            }
        }
    }
    if let Some(content) = item.get("content").and_then(Value::as_str) {
        return extract_cwd_from_content(content);
    }
    None
}

fn parse_transcript(path: &Path) -> TranscriptInfo {
    let Ok(file) = File::open(path) else {
        return TranscriptInfo::default();
    };
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    let mut explicit_title: Option<String> = None;
    let mut fallback_title: Option<String> = None;
    let mut latest: Option<DateTime<Utc>> = None;
    let mut cwd: Option<String> = None;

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

        if let Some(ts) = item
            .get("created_at")
            .and_then(Value::as_str)
            .and_then(parse_timestamp)
            && latest.is_none_or(|cur| ts > cur)
        {
            latest = Some(ts);
        }

        if cwd.is_none() {
            cwd = extract_cwd_from_item(&item);
        }

        if item.get("type").and_then(Value::as_str) == Some("USER_INPUT")
            && let Some(raw_content) = item.get("content").and_then(Value::as_str)
        {
            let cleaned = clean_user_content(raw_content);
            if !cleaned.is_empty() {
                if item.get("source").and_then(Value::as_str) == Some("USER_EXPLICIT") {
                    if explicit_title.is_none() {
                        explicit_title = Some(cleaned);
                    }
                } else if fallback_title.is_none() {
                    fallback_title = Some(cleaned);
                }
            }
        }
    }

    TranscriptInfo {
        title: explicit_title.or(fallback_title),
        updated: latest,
        cwd,
    }
}

fn select_transcript_path(conv_dir: &Path) -> Option<PathBuf> {
    let logs_dir = conv_dir.join(".system_generated").join("logs");
    for name in ["transcript.jsonl", "transcript_full.jsonl"] {
        let candidate = logs_dir.join(name);
        if let Ok(meta) = fs::symlink_metadata(&candidate)
            && !meta.file_type().is_symlink()
            && meta.is_file()
        {
            return Some(candidate);
        }
    }
    None
}

/// Provider for local Antigravity CLI (`agy`) sessions and `$AGY_HOME` data.
pub struct AgyProvider {
    root: PathBuf,
    bin: Option<PathBuf>,
}

impl AgyProvider {
    /// Construct an `AgyProvider` from environment variables (`AGY_HOME`, `AGY_BIN`).
    pub fn from_env() -> Self {
        Self {
            root: resolve_home_root("AGY_HOME", &[".gemini", "antigravity-cli"]),
            bin: resolve_binary("AGY_BIN", "agy"),
        }
    }

    /// Construct an `AgyProvider` with explicit configuration (primarily for testing).
    pub fn with_config(root: PathBuf, bin: Option<PathBuf>) -> Self {
        Self { root, bin }
    }
}

impl Provider for AgyProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Agy
    }

    fn label(&self) -> &'static str {
        ProviderKind::Agy.label()
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            can_archive: false,
            can_delete_official: false,
            can_delete_local: true,
            can_resume: true,
            can_purge_project: false,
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
        let brain_dir = self.root.join("brain");

        let Ok(entries) = fs::read_dir(&brain_dir) else {
            return DiscoveryResult {
                sessions: Vec::new(),
                fallback_note: None,
            };
        };

        let mut sessions = Vec::new();
        let mut checked: usize = 0;

        for entry_res in entries {
            let Ok(entry) = entry_res else {
                continue;
            };
            let conv_dir = entry.path();
            let Ok(meta) = fs::symlink_metadata(&conv_dir) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_dir() {
                continue;
            }
            let dir_name = entry.file_name().to_string_lossy().into_owned();
            if dir_name.is_empty() || dir_name.starts_with('.') {
                continue;
            }

            checked += 1;
            progress(format!("正在扫描 AGY brain/，已检查 {checked} 个会话"));

            let transcript_path = select_transcript_path(&conv_dir);
            let info = transcript_path
                .as_deref()
                .map(parse_transcript)
                .unwrap_or_default();

            let cwd = info.cwd.unwrap_or_default();
            if let Some(target_dir) = dir_ref
                && (cwd.is_empty() || canonical_directory(Path::new(&cwd)) != target_dir)
            {
                continue;
            }

            let (raw_size, complete) = data_size(&conv_dir, &mut HashSet::new());
            let (size_bytes, size_error) = if complete {
                (Some(raw_size), None)
            } else {
                (None, Some("目录扫描不完整".to_string()))
            };

            let updated = info
                .updated
                .or_else(|| {
                    transcript_path
                        .as_deref()
                        .and_then(|p| fs::metadata(p).ok())
                        .and_then(|m| m.modified().ok())
                        .map(DateTime::<Utc>::from)
                })
                .or_else(|| meta.modified().ok().map(DateTime::<Utc>::from))
                .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).unwrap());

            sessions.push(Session {
                source: ProviderKind::Agy,
                updated,
                state: "local".to_string(),
                status: "unknown".to_string(),
                session_id: dir_name,
                size_bytes,
                size_error,
                title: info.title.unwrap_or_else(|| DEFAULT_TITLE.to_string()),
                cwd,
                path: Some(conv_dir),
            });
        }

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
                detail: "会话缺少本地目录路径".to_string(),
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

        let Some(file_name) = path.file_name() else {
            return ActionResult {
                ok: false,
                detail: "目标路径不在 AGY brain/ 目录内，拒绝删除".to_string(),
            };
        };

        let Ok(expected_parent) = self.root.join("brain").canonicalize() else {
            return ActionResult {
                ok: false,
                detail: "无法解析 AGY brain 目录".to_string(),
            };
        };

        let actual_parent = path.parent().and_then(|p| p.canonicalize().ok());
        if actual_parent.as_ref() != Some(&expected_parent) {
            return ActionResult {
                ok: false,
                detail: "目标路径不在 AGY brain/ 目录内，拒绝删除".to_string(),
            };
        }

        let target = expected_parent.join(file_name);
        let meta = match fs::symlink_metadata(&target) {
            Ok(meta) => meta,
            Err(err) => {
                return ActionResult {
                    ok: false,
                    detail: format!("无法读取会话目录：{err}"),
                };
            }
        };

        if meta.file_type().is_symlink() {
            return ActionResult {
                ok: false,
                detail: "拒绝删除符号链接".to_string(),
            };
        }
        if !meta.is_dir() {
            return ActionResult {
                ok: false,
                detail: "目标不是目录，拒绝删除".to_string(),
            };
        }

        let resolved_parent = target
            .canonicalize()
            .ok()
            .and_then(|c| c.parent().map(Path::to_path_buf));

        if resolved_parent.as_ref() != Some(&expected_parent) {
            return ActionResult {
                ok: false,
                detail: "目标路径不在 AGY brain/ 目录内，拒绝删除".to_string(),
            };
        }

        match fs::remove_dir_all(&target) {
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
            detail: "AGY 不支持归档或取消归档会话".to_string(),
        }
    }

    fn resume_command(&self, session: &Session) -> Result<Vec<String>, String> {
        let Some(ref bin) = self.bin else {
            return Err("找不到 agy 命令".to_string());
        };
        Ok(vec![
            bin.to_string_lossy().into_owned(),
            "--conversation".to_string(),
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
            let (description, impact, basis, action) = describe_data_entry(&self.root, &path, kind);
            let (size_bytes, complete) = data_size(&path, &mut seen);
            let updated = meta
                .modified()
                .map(DateTime::<Utc>::from)
                .unwrap_or_else(|_| DateTime::<Utc>::from_timestamp(0, 0).unwrap());

            entries.push(DataEntry {
                source: ProviderKind::Agy,
                path,
                kind,
                size_bytes,
                updated,
                description,
                impact,
                basis,
                action: if complete { action } else { "只读".to_string() },
                complete,
                purge_target: None,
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

        let brain = by_name.get("brain").map(|e| e.size_bytes).unwrap_or(0);
        let skills = by_name.get("skills").map(|e| e.size_bytes).unwrap_or(0);
        let plugins = by_name.get("plugins").map(|e| e.size_bytes).unwrap_or(0);
        let logs = by_name.get("logs").map(|e| e.size_bytes).unwrap_or(0);

        vec![
            format!(
                "会话 brain/ {}：按 Enter 查看各会话占用，或按 d 跳转 AGY 会话列表。",
                human_size(Some(brain))
            ),
            format!(
                "技能 {}、插件 {}、日志 {}：当前在 codu 中只读。",
                human_size(Some(skills)),
                human_size(Some(plugins)),
                human_size(Some(logs))
            ),
            "AGY 暂无官方删除接口；如需清理单个本地会话目录，请使用 --allow-local-delete。"
                .to_string(),
        ]
    }

    fn purge_project(&self, _target_path: &str, _dry_run: bool) -> ActionResult {
        ActionResult {
            ok: false,
            detail: "AGY 不支持按项目清理".to_string(),
        }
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
            source: ProviderKind::Agy,
            updated: DateTime::<Utc>::from_timestamp(100, 0).unwrap(),
            state: "local".to_string(),
            status: "unknown".to_string(),
            session_id: id.to_string(),
            size_bytes: Some(0),
            size_error: None,
            title: "title".to_string(),
            cwd: String::new(),
            path,
        }
    }

    #[test]
    fn test_agy_discovers_transcript_strips_user_request_and_falls_back_to_full() {
        let missing_root = TempDir::new().unwrap();
        let missing_provider =
            AgyProvider::with_config(missing_root.path().join("nonexistent"), None);
        let empty = missing_provider.discover_sessions(None, &noop_progress);
        assert!(empty.sessions.is_empty());
        assert!(empty.fallback_note.is_none());

        let root = TempDir::new().unwrap();
        let brain = root.path().join("brain");
        fs::create_dir_all(&brain).unwrap();

        let workspace_dir = TempDir::new().unwrap();
        let workspace_str = workspace_dir.path().to_string_lossy().into_owned();

        // Session 1: primary transcript.jsonl with non-UTF8 bytes, malformed JSON, SYSTEM_MESSAGE cwd,
        // non-explicit USER_INPUT before USER_EXPLICIT <USER_REQUEST>.
        let conv1 = brain.join("conv-uuid-1");
        let logs1 = conv1.join(".system_generated").join("logs");
        fs::create_dir_all(&logs1).unwrap();
        let mut f1 = File::create(logs1.join("transcript.jsonl")).unwrap();
        f1.write_all(b"\xff\xfe{not valid json\n").unwrap();
        writeln!(
            f1,
            "{}",
            json!({
                "type": "SYSTEM_MESSAGE",
                "source": "SYSTEM",
                "created_at": "2026-12-06T01:00:00Z",
                "content": format!(
                    "<user_information>\nActive Workspaces:\n- /nonexistent/path/should/ignore\nCommand Working Directory: {workspace_str}\n</user_information>"
                )
            })
        )
        .unwrap();
        writeln!(
            f1,
            "{}",
            json!({
                "type": "USER_INPUT",
                "source": "SYSTEM",
                "created_at": "2026-12-06T01:01:00Z",
                "content": "Background injected prompt"
            })
        )
        .unwrap();
        writeln!(
            f1,
            "{}",
            json!({
                "type": "USER_INPUT",
                "source": "USER_EXPLICIT",
                "created_at": "2026-12-06T01:02:00Z",
                "content": "<USER_REQUEST>\n  Fix   AGY\ttranscript\nparser  \n</USER_REQUEST>"
            })
        )
        .unwrap();
        writeln!(
            f1,
            "{}",
            json!({
                "type": "PLANNER_RESPONSE",
                "source": "MODEL",
                "created_at": "2026-12-06T01:05:30Z",
                "content": "Done"
            })
        )
        .unwrap();

        // Session 2: missing transcript.jsonl -> falls back to transcript_full.jsonl without USER_EXPLICIT.
        let conv2 = brain.join("conv-uuid-2");
        let logs2 = conv2.join(".system_generated").join("logs");
        fs::create_dir_all(&logs2).unwrap();
        let mut f2 = File::create(logs2.join("transcript_full.jsonl")).unwrap();
        writeln!(f2, "{{corrupt line").unwrap();
        writeln!(
            f2,
            "{}",
            json!({
                "type": "USER_INPUT",
                "source": "OTHER",
                "created_at": "2026-12-06T02:00:00Z",
                "content": "<USER_REQUEST>Fallback full transcript</USER_REQUEST>"
            })
        )
        .unwrap();

        // Session 3: empty directory without transcript -> default title & empty cwd.
        let conv3 = brain.join("conv-uuid-3");
        fs::create_dir_all(&conv3).unwrap();

        // Hidden dir & regular file & symlinked dir inside brain/ must all be skipped.
        fs::create_dir_all(brain.join(".hidden-dir")).unwrap();
        fs::write(brain.join("stray-file.txt"), b"ignore").unwrap();
        #[cfg(unix)]
        {
            let outside = TempDir::new().unwrap();
            std::os::unix::fs::symlink(outside.path(), brain.join("symlink-conv")).unwrap();
        }

        let provider = AgyProvider::with_config(root.path().to_path_buf(), None);
        let result = provider.discover_sessions(None, &noop_progress);
        assert!(result.fallback_note.is_none());
        assert_eq!(result.sessions.len(), 3);

        let by_id: HashMap<&str, &Session> = result
            .sessions
            .iter()
            .map(|s| (s.session_id.as_str(), s))
            .collect();

        let s1 = by_id.get("conv-uuid-1").unwrap();
        assert_eq!(s1.source, ProviderKind::Agy);
        assert_eq!(s1.state, "local");
        assert_eq!(s1.status, "unknown");
        assert_eq!(s1.title, "Fix AGY transcript parser");
        assert_eq!(s1.cwd, workspace_str);
        assert_eq!(
            s1.updated,
            DateTime::parse_from_rfc3339("2026-12-06T01:05:30Z")
                .unwrap()
                .with_timezone(&Utc)
        );
        assert!(s1.size_bytes.is_some());
        assert!(s1.size_error.is_none());
        assert_eq!(s1.path.as_deref(), Some(conv1.as_path()));

        let s2 = by_id.get("conv-uuid-2").unwrap();
        assert_eq!(s2.title, "Fallback full transcript");
        assert_eq!(s2.cwd, "");

        let s3 = by_id.get("conv-uuid-3").unwrap();
        assert_eq!(s3.title, "（无名称或简介）");
        assert_eq!(s3.cwd, "");

        // Directory filter must match conv-uuid-1 and exclude empty-cwd sessions.
        let filtered = provider.discover_sessions(Some(workspace_dir.path()), &noop_progress);
        assert_eq!(filtered.sessions.len(), 1);
        assert_eq!(filtered.sessions[0].session_id, "conv-uuid-1");
    }

    #[test]
    fn test_agy_resume_command_and_archive_unsupported() {
        let root = TempDir::new().unwrap();
        let provider_with_bin = AgyProvider::with_config(
            root.path().to_path_buf(),
            Some(PathBuf::from("/usr/local/bin/agy")),
        );
        let session = make_session("abc-123", None);

        let caps = provider_with_bin.capabilities();
        assert!(!caps.can_archive);
        assert!(!caps.can_delete_official);
        assert!(caps.can_delete_local);
        assert!(caps.can_resume);
        assert!(!caps.can_purge_project);

        let cmd = provider_with_bin.resume_command(&session).unwrap();
        assert_eq!(
            cmd,
            vec![
                "/usr/local/bin/agy".to_string(),
                "--conversation".to_string(),
                "abc-123".to_string(),
            ]
        );

        let archive_res = provider_with_bin.toggle_archive(&session);
        assert!(!archive_res.ok);

        let purge_res = provider_with_bin.purge_project("/tmp/proj", true);
        assert!(!purge_res.ok);

        let provider_no_bin = AgyProvider::with_config(root.path().to_path_buf(), None);
        assert!(provider_no_bin.resume_command(&session).is_err());
    }

    #[test]
    fn test_agy_delete_default_readonly_and_opt_in_containment() {
        let root = TempDir::new().unwrap();
        let brain = root.path().join("brain");
        fs::create_dir_all(&brain).unwrap();

        let valid_conv = brain.join("valid-uuid");
        fs::create_dir_all(&valid_conv).unwrap();
        fs::write(valid_conv.join("notes.txt"), b"keep me").unwrap();

        let provider = AgyProvider::with_config(root.path().to_path_buf(), None);
        let valid_session = make_session("valid-uuid", Some(valid_conv.clone()));

        // Default allow_local_delete = false refuses without deleting.
        let denied = provider.delete_session(&valid_session, false);
        assert!(!denied.ok);
        assert_eq!(denied.detail, REFUSE_DEFAULT_DELETE);
        assert!(valid_conv.exists());

        // Path outside brain/ (sibling dir under root) must be refused even with allow_local_delete=true.
        let sibling_dir = root.path().join("skills");
        fs::create_dir_all(&sibling_dir).unwrap();
        let outside_session = make_session("skills", Some(sibling_dir.clone()));
        let outside_res = provider.delete_session(&outside_session, true);
        assert!(!outside_res.ok);
        assert!(sibling_dir.exists());

        // Path traversal escaping brain/ must be refused.
        let traversal_session = make_session("escape", Some(brain.join("..").join("skills")));
        let traversal_res = provider.delete_session(&traversal_session, true);
        assert!(!traversal_res.ok);
        assert!(sibling_dir.exists());

        // Symlinked dir inside brain/ must be refused without deleting target.
        #[cfg(unix)]
        {
            let target_outside = TempDir::new().unwrap();
            let marker = target_outside.path().join("important.txt");
            fs::write(&marker, b"important").unwrap();
            let symlink_conv = brain.join("linked-uuid");
            std::os::unix::fs::symlink(target_outside.path(), &symlink_conv).unwrap();

            let link_session = make_session("linked-uuid", Some(symlink_conv.clone()));
            let link_res = provider.delete_session(&link_session, true);
            assert!(!link_res.ok);
            assert!(symlink_conv.symlink_metadata().is_ok());
            assert!(marker.exists());

            // Trailing slash on symlinked dir must still be caught as a symlink.
            let trailing_slash = PathBuf::from(format!("{}/", symlink_conv.display()));
            let trailing_res =
                provider.delete_session(&make_session("linked-slash", Some(trailing_slash)), true);
            assert!(!trailing_res.ok);
            assert!(symlink_conv.symlink_metadata().is_ok());
            assert!(marker.exists());
        }

        // CurDir component inside path must also be refused.
        let dot_path = PathBuf::from(format!("{}/./valid-uuid", brain.display()));
        let dot_res = provider.delete_session(&make_session("dot-uuid", Some(dot_path)), true);
        assert!(!dot_res.ok);
        assert!(valid_conv.exists());

        // Valid brain/<uuid> dir is deleted when allow_local_delete = true.
        let deleted = provider.delete_session(&valid_session, true);
        assert!(deleted.ok, "expected delete ok, got: {}", deleted.detail);
        assert!(!valid_conv.exists());
    }

    #[test]
    fn test_agy_data_view_classifies_brain_as_sessions() {
        let root = TempDir::new().unwrap();
        let brain = root.path().join("brain");
        let mcp = root.path().join("mcp");
        let skills = root.path().join("skills");
        fs::create_dir_all(brain.join("conv-1")).unwrap();
        fs::create_dir_all(&mcp).unwrap();
        fs::create_dir_all(&skills).unwrap();
        fs::write(brain.join("conv-1/data.bin"), vec![0u8; 4096]).unwrap();
        fs::write(root.path().join("settings.json"), b"{}").unwrap();

        let provider = AgyProvider::with_config(root.path().to_path_buf(), None);
        let entries = provider.list_data_entries(root.path()).unwrap();

        let by_name: HashMap<String, &DataEntry> = entries
            .iter()
            .filter_map(|e| {
                e.path
                    .file_name()
                    .map(|n| (n.to_string_lossy().into_owned(), e))
            })
            .collect();

        assert_eq!(by_name["brain"].action, "会话");
        assert_eq!(by_name["brain"].source, ProviderKind::Agy);
        assert_eq!(by_name["settings.json"].action, "只读");
        assert_eq!(by_name["mcp"].action, "只读");
        assert_eq!(by_name["skills"].action, "只读");

        let advice = provider.data_advice(&entries);
        assert!(!advice.is_empty());
        assert!(advice.iter().any(|line| line.contains("brain/")));
    }

    #[test]
    fn test_extract_after_label_handles_non_ascii_without_panic() {
        assert_eq!(extract_after_label("İstanbul", &["working directory:"]), None);
        assert_eq!(extract_after_label("中文前缀内容", &["cwd:"]), None);
        assert_eq!(
            extract_after_label("  CWD:  /tmp/proj  ", &["cwd:"]),
            Some("/tmp/proj")
        );
    }
}
