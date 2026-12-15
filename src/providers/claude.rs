use crate::fs_util::{
    canonical_directory, data_size, ensure_real_dir, for_each_bounded_line, human_size,
    is_absolute_or_tilde, is_safe_session_id, normalize_text, operation_timeout, parse_timestamp,
    read_bounded_preview_lines, sanitize_single_line, strip_ansi_escapes,
};
use crate::models::{
    ActionResult, DataEntry, DiscoveryResult, PreviewMessage, ProviderCapabilities, ProviderKind,
    Session, SessionRuntimeState,
};
#[cfg(test)]
use crate::providers::default_home_root;
use crate::providers::{
    Provider, REPROBE_TTL, collect_preview_messages, probe_timeout, reprobe_timeout,
    resolve_binary, resolve_home_root, run_noninteractive_command_with_env,
};
use chrono::{DateTime, Utc};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, Metadata};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

const DEFAULT_TITLE: &str = "（无名称或简介）";
const REFUSE_DEFAULT_DELETE: &str =
    "Claude Code 暂无官方单会话删除接口；可在数据视图使用项目级 purge，或加 --allow-local-delete";
const JSONL_SCAN_MAX_LINE_BYTES: usize = 512 * 1024;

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
        ("已安装的 Claude Code 插件目录。", "删除可能使插件不可用。"),
    ),
    (
        "skills",
        ("用户安装或创建的技能目录。", "删除会失去自定义技能。"),
    ),
    (
        "cache",
        ("Claude Code 本地缓存目录。", "删除影响未确认；当前只读。"),
    ),
    (
        "history.jsonl",
        ("本地输入历史记录。", "删除会失去历史输入记录。"),
    ),
    (
        "shell-snapshots",
        (
            "会话使用的 shell 环境快照目录。",
            "删除影响未确认；当前只读。",
        ),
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

fn extract_claude_message_text(item: &Map<String, Value>) -> Option<String> {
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

fn parse_claude_preview_line(raw: &[u8]) -> Option<PreviewMessage> {
    let Value::Object(item) = serde_json::from_slice::<Value>(raw).ok()? else {
        return None;
    };
    let role = match item.get("type").and_then(Value::as_str)? {
        "user" => "用户",
        "assistant" => "助手",
        _ => return None,
    };
    let text = extract_claude_message_text(&item)?;
    Some(PreviewMessage {
        role: role.to_string(),
        text,
    })
}

fn parse_claude_jsonl(path: &Path) -> ClaudeJsonlInfo {
    let mut session_id: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut latest: Option<DateTime<Utc>> = None;
    let mut latest_summary: Option<String> = None;
    let mut first_user: Option<String> = None;

    let _ = for_each_bounded_line(path, JSONL_SCAN_MAX_LINE_BYTES, |raw| {
        let Ok(Value::Object(item)) = serde_json::from_slice::<Value>(raw) else {
            return true;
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
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        {
            cwd = Some(dir);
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
                first_user = extract_claude_message_text(&item);
            }
            _ => {}
        }

        true
    });

    ClaudeJsonlInfo {
        session_id,
        cwd,
        updated: latest,
        title: latest_summary.or(first_user),
    }
}

fn is_valid_purge_cwd(raw: &str) -> bool {
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return false;
    }
    let path = Path::new(raw);
    path.is_absolute() && path.parent().is_some() && canonical_directory(path).parent().is_some()
}

fn resolve_project_purge_target(proj_dir: &Path) -> Option<String> {
    let real_proj_dir = ensure_real_dir(proj_dir).ok()?;
    let Ok(entries) = fs::read_dir(&real_proj_dir) else {
        return None;
    };
    let mut paths: Vec<PathBuf> = entries
        .collect::<Result<Vec<_>, _>>()
        .ok()?
        .into_iter()
        .map(|e| e.path())
        .filter(|p| is_non_symlink_jsonl(p))
        .collect();
    paths.sort();

    let mut chosen_raw: Option<String> = None;
    let mut chosen_canon: Option<PathBuf> = None;

    for path in paths {
        let mut file_cwd: Option<String> = None;
        for_each_bounded_line(&path, JSONL_SCAN_MAX_LINE_BYTES, |raw| {
            let Ok(Value::Object(item)) = serde_json::from_slice::<Value>(raw) else {
                return true;
            };
            if let Some(cwd) = item
                .get("cwd")
                .and_then(Value::as_str)
                .filter(|s| is_valid_purge_cwd(s))
            {
                file_cwd = Some(cwd.to_string());
                return false;
            }
            true
        })
        .ok()?;
        if let Some(cwd) = file_cwd {
            let canon = canonical_directory(Path::new(&cwd));
            match &chosen_canon {
                None => {
                    chosen_canon = Some(canon);
                    chosen_raw = Some(cwd);
                }
                Some(prev) if prev == &canon => {}
                Some(_) => return None,
            }
        }
    }
    chosen_raw
}

struct DiscoveredJsonlFile {
    file_path: PathBuf,
    file_meta: Metadata,
    session_id: String,
    info: ClaudeJsonlInfo,
}

fn scan_projects_dir(root: &Path, progress: &dyn Fn(String)) -> Vec<DiscoveredJsonlFile> {
    let projects_dir = root.join("projects");
    let Ok(real_projects_dir) = ensure_real_dir(&projects_dir) else {
        return Vec::new();
    };
    let Ok(project_entries) = fs::read_dir(&real_projects_dir) else {
        return Vec::new();
    };

    let mut files = Vec::new();
    let mut checked: usize = 0;

    for proj_res in project_entries {
        let Ok(proj_entry) = proj_res else {
            continue;
        };
        let real_proj_dir = proj_entry.path();
        let Ok(proj_meta) = fs::symlink_metadata(&real_proj_dir) else {
            continue;
        };
        if proj_meta.file_type().is_symlink() || !proj_meta.is_dir() {
            continue;
        }
        let proj_dir = projects_dir.join(proj_entry.file_name());

        let Ok(file_entries) = fs::read_dir(&real_proj_dir) else {
            continue;
        };

        for file_res in file_entries {
            let Ok(file_entry) = file_res else {
                continue;
            };
            let real_file_path = file_entry.path();
            let Ok(file_meta) = fs::symlink_metadata(&real_file_path) else {
                continue;
            };
            if file_meta.file_type().is_symlink()
                || !file_meta.is_file()
                || real_file_path.extension().and_then(|e| e.to_str()) != Some("jsonl")
            {
                continue;
            }
            let file_path = proj_dir.join(file_entry.file_name());

            checked += 1;
            progress(format!(
                "正在扫描 Claude Code projects/，已检查 {checked} 个会话"
            ));

            let info = parse_claude_jsonl(&real_file_path);
            let session_id = info
                .session_id
                .clone()
                .or_else(|| {
                    file_path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                })
                .unwrap_or_default();
            if !is_safe_session_id(&session_id) {
                continue;
            }

            files.push(DiscoveredJsonlFile {
                file_path,
                file_meta,
                session_id,
                info,
            });
        }
    }

    files
}

fn collect_subagent_jsonl_files(
    dir: &Path,
    in_subagents: bool,
    depth_remaining: usize,
    out: &mut Vec<PathBuf>,
) {
    let Ok(real_dir) = ensure_real_dir(dir) else {
        return;
    };
    let Ok(entries) = fs::read_dir(&real_dir) else {
        return;
    };
    for entry_res in entries {
        let Ok(entry) = entry_res else {
            continue;
        };
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_file() {
            if in_subagents && path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                out.push(path);
            }
        } else if meta.is_dir() && depth_remaining > 0 {
            let is_subagents_dir = entry.file_name() == OsStr::new("subagents");
            if in_subagents || is_subagents_dir {
                collect_subagent_jsonl_files(&path, true, depth_remaining - 1, out);
            } else {
                // Also descend into `<session-dir>/subagents/` (one extra hop) without scanning arbitrary nested dirs.
                let sub = path.join("subagents");
                if ensure_real_dir(&sub).is_ok() {
                    collect_subagent_jsonl_files(
                        &sub,
                        true,
                        depth_remaining.saturating_sub(2),
                        out,
                    );
                }
            }
        }
    }
}

/// Scope the guard to the selected transcript directory, including existing subagent logs.
fn collect_project_session_ids(project_dir: &Path) -> std::io::Result<HashSet<String>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(project_dir)? {
        let path = entry?.path();
        if is_non_symlink_jsonl(&path) {
            files.push(path);
        }
    }
    collect_subagent_jsonl_files(project_dir, false, 2, &mut files);
    let mut ids = HashSet::new();
    for file in files {
        if let Some(stem) = file.file_stem().and_then(OsStr::to_str) {
            ids.insert(stem.to_owned());
        }
        if let Some(id) = parse_claude_jsonl(&file).session_id {
            ids.insert(id);
        }
    }
    Ok(ids)
}

/// The official dry run can list tasks and file history before the project.
/// Only the unique projects/<name> entry proves which transcript directory will be removed.
fn preview_matches_project(preview: &str, selected: &Path) -> bool {
    let mut projects = preview
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("dir:"))
        .map(|path| Path::new(path.trim_start()))
        .filter(|path| path.parent().and_then(Path::file_name) == Some(OsStr::new("projects")));
    let Some(project) = projects.next() else {
        return false;
    };
    projects.next().is_none()
        && project.is_absolute()
        && ensure_real_dir(project).is_ok_and(|dir| dir == selected)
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

fn effective_claude_cli_root() -> PathBuf {
    resolve_home_root("CLAUDE_CONFIG_DIR", &[".claude"])
}

#[cfg(test)]
fn effective_claude_cli_root_from(config_dir: Option<&OsStr>) -> PathBuf {
    if let Some(val) = config_dir.filter(|v| !v.is_empty()) {
        return canonical_directory(Path::new(val));
    }
    default_home_root(&[".claude"])
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ClaudeAgentsParse {
    EmptyValid,
    FullValid {
        active_by_id: HashMap<String, String>,
        active_cwds: HashSet<PathBuf>,
    },
    IncompleteOrFailed {
        active_by_id: HashMap<String, String>,
        active_cwds: HashSet<PathBuf>,
        reason: String,
    },
}

enum AgentsSnapshot {
    Full {
        fetched_at: Instant,
        active_by_id: HashMap<String, String>,
    },
    IncompleteOrFailed {
        fetched_at: Instant,
        active_by_id: HashMap<String, String>,
        active_cwds: HashSet<PathBuf>,
        reason: String,
    },
}

// Denylist only explicit terminal/inactive states; interactive sessions with missing or "idle"
// status remain active so they are treated as Running.
fn is_agent_entry_inactive(obj: &Map<String, Value>) -> bool {
    // A background turn may be done while the interactive process is still alive.
    if obj
        .get("pid")
        .and_then(Value::as_u64)
        .is_some_and(|pid| pid > 0)
        || ["running", "active"]
            .iter()
            .any(|k| obj.get(*k).and_then(Value::as_bool) == Some(true))
        || obj.get("status").and_then(Value::as_str).is_some_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "busy" | "waiting" | "idle" | "running"
            )
        })
    {
        return false;
    }
    if obj.get("running").and_then(Value::as_bool) == Some(false) {
        return true;
    }
    if obj.get("active").and_then(Value::as_bool) == Some(false) {
        return true;
    }
    for key in ["status", "state"] {
        if let Some(val) = obj.get(key).and_then(Value::as_str) {
            let normalized = val.trim().to_ascii_lowercase();
            if matches!(
                normalized.as_str(),
                "completed"
                    | "done"
                    | "stopped"
                    | "exited"
                    | "failed"
                    | "cancelled"
                    | "canceled"
                    | "terminated"
                    | "killed"
            ) {
                return true;
            }
        }
    }
    false
}

fn extract_agent_session_id(obj: &Map<String, Value>) -> Option<String> {
    // The background job id is not a resumable session identifier.
    for key in ["sessionId", "session_id"] {
        if let Some(raw) = obj.get(key).and_then(Value::as_str) {
            let trimmed = raw.trim();
            if is_safe_session_id(trimmed) {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn extract_agent_cwd(obj: &Map<String, Value>) -> Option<String> {
    for key in ["cwd", "workingDirectory", "working_directory"] {
        if let Some(raw) = obj.get(key).and_then(Value::as_str)
            && is_absolute_or_tilde(raw)
        {
            return Some(raw.to_owned());
        }
    }
    None
}

fn extract_agent_running_status(obj: &Map<String, Value>) -> String {
    for key in ["status", "state"] {
        if let Some(raw) = obj.get(key).and_then(Value::as_str) {
            let normalized = sanitize_single_line(raw).to_ascii_lowercase();
            if !normalized.is_empty() {
                return if normalized == "idle" {
                    "running".to_string()
                } else {
                    normalized
                };
            }
        }
    }
    "running".to_string()
}

fn sanitize_multiline_lines(raw: &str) -> String {
    let lines: Vec<String> = raw.lines().map(sanitize_single_line).collect();
    lines.join("\n").trim().to_string()
}

fn parse_claude_agents_output(raw_stdout: &str) -> ClaudeAgentsParse {
    let clean = strip_ansi_escapes(raw_stdout);
    let Ok(val) = serde_json::from_str::<Value>(clean.trim()) else {
        return ClaudeAgentsParse::IncompleteOrFailed {
            active_by_id: HashMap::new(),
            active_cwds: HashSet::new(),
            reason: "claude agents --json 输出不是合法 JSON".to_string(),
        };
    };
    let Value::Array(items) = val else {
        return ClaudeAgentsParse::IncompleteOrFailed {
            active_by_id: HashMap::new(),
            active_cwds: HashSet::new(),
            reason: "claude agents --json 输出不是 JSON 数组".to_string(),
        };
    };
    if items.is_empty() {
        return ClaudeAgentsParse::EmptyValid;
    }

    let mut invalid_entries: usize = 0;
    let mut active_by_id: HashMap<String, String> = HashMap::new();
    let mut active_cwds: HashSet<PathBuf> = HashSet::new();

    for item in items {
        let Some(obj) = item.as_object() else {
            invalid_entries += 1;
            continue;
        };
        if is_agent_entry_inactive(obj) {
            continue;
        }
        if let Some(cwd) = extract_agent_cwd(obj) {
            active_cwds.insert(canonical_directory(Path::new(&cwd)));
        }
        let Some(session_id) = extract_agent_session_id(obj) else {
            invalid_entries += 1;
            continue;
        };
        let status = extract_agent_running_status(obj);
        active_by_id.entry(session_id).or_insert(status);
    }

    if invalid_entries > 0 {
        return ClaudeAgentsParse::IncompleteOrFailed {
            active_by_id,
            active_cwds,
            reason: format!(
                "claude agents --json 解析不完整（{invalid_entries} 条记录格式无效或缺少会话 ID）"
            ),
        };
    }

    ClaudeAgentsParse::FullValid {
        active_by_id,
        active_cwds,
    }
}

/// Provider for local Claude Code (`claude`) sessions and `$CLAUDE_HOME` data.
pub struct ClaudeProvider {
    root: PathBuf,
    bin: Option<PathBuf>,
    timeout: Duration,
    cli_enabled_for_test: bool,
    raw_claude_config_dir: Option<OsString>,
    #[cfg(test)]
    cli_root_override: Option<PathBuf>,
}

impl ClaudeProvider {
    /// Construct a `ClaudeProvider` from environment variables
    /// (`CLAUDE_HOME`, `CLAUDE_CONFIG_DIR`, `CLAUDE_BIN`, `CODU_TIMEOUT`).
    pub fn from_env() -> Self {
        let raw_claude_config_dir = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|v| !v.is_empty());
        let root = if std::env::var_os("CLAUDE_HOME").is_some_and(|v| !v.is_empty()) {
            resolve_home_root("CLAUDE_HOME", &[".claude"])
        } else {
            effective_claude_cli_root()
        };
        Self {
            root,
            bin: resolve_binary("CLAUDE_BIN", "claude"),
            timeout: operation_timeout(),
            cli_enabled_for_test: false,
            raw_claude_config_dir,
            #[cfg(test)]
            cli_root_override: None,
        }
    }

    /// Construct a `ClaudeProvider` with explicit configuration (primarily for testing).
    ///
    /// Leaves `cli_enabled_for_test` as `false` so non-matching roots enforce the root-consistency guard.
    pub fn with_config(root: PathBuf, bin: Option<PathBuf>, timeout: Duration) -> Self {
        Self {
            root,
            bin,
            timeout,
            cli_enabled_for_test: false,
            raw_claude_config_dir: None,
            #[cfg(test)]
            cli_root_override: None,
        }
    }

    /// Construct a `ClaudeProvider` with explicit CLI consistency toggle for unit tests.
    pub fn with_test_cli_config(
        root: PathBuf,
        bin: Option<PathBuf>,
        timeout: Duration,
        cli_enabled: bool,
    ) -> Self {
        Self {
            root,
            bin,
            timeout,
            cli_enabled_for_test: cli_enabled,
            raw_claude_config_dir: None,
            #[cfg(test)]
            cli_root_override: None,
        }
    }

    #[cfg(test)]
    fn from_test_env(
        claude_home: Option<&OsStr>,
        claude_config_dir: Option<&OsStr>,
        bin: Option<PathBuf>,
    ) -> Self {
        let raw_claude_config_dir = claude_config_dir
            .filter(|v| !v.is_empty())
            .map(OsStr::to_os_string);
        let cli_root = effective_claude_cli_root_from(claude_config_dir);
        let root = if let Some(val) = claude_home.filter(|v| !v.is_empty()) {
            effective_claude_cli_root_from(Some(val))
        } else {
            cli_root.clone()
        };
        Self {
            root,
            bin,
            timeout: Duration::from_secs(5),
            cli_enabled_for_test: false,
            raw_claude_config_dir,
            cli_root_override: Some(cli_root),
        }
    }

    fn cli_root_consistent(&self) -> bool {
        if self.cli_enabled_for_test {
            return true;
        }
        #[cfg(test)]
        if let Some(ref override_root) = self.cli_root_override {
            return canonical_directory(&self.root) == canonical_directory(override_root);
        }
        canonical_directory(&self.root) == canonical_directory(&effective_claude_cli_root())
    }

    fn needs_expanded_claude_config_dir(&self) -> bool {
        if !self.cli_root_consistent() {
            return false;
        }
        self.raw_claude_config_dir.as_deref().is_some_and(|raw| {
            let s = raw.to_string_lossy();
            s == "~" || s.starts_with("~/") || s.starts_with("~\\") || !Path::new(raw).is_absolute()
        })
    }

    fn claude_env_overrides(&self) -> Vec<(&'static str, &OsStr)> {
        if self.needs_expanded_claude_config_dir() {
            vec![("CLAUDE_CONFIG_DIR", self.root.as_os_str())]
        } else {
            Vec::new()
        }
    }

    fn can_use_claude_cli(&self) -> bool {
        self.bin.is_some() && self.cli_root_consistent()
    }

    fn probe_claude_agents(&self, timeout: Duration) -> ClaudeAgentsParse {
        if !self.cli_root_consistent() {
            return ClaudeAgentsParse::IncompleteOrFailed {
                active_by_id: HashMap::new(),
                active_cwds: HashSet::new(),
                reason: "当前浏览的数据目录与 Claude CLI 配置目录不一致".to_string(),
            };
        }
        let Some(ref bin) = self.bin else {
            return ClaudeAgentsParse::IncompleteOrFailed {
                active_by_id: HashMap::new(),
                active_cwds: HashSet::new(),
                reason: "找不到 claude 命令".to_string(),
            };
        };

        let env_overrides = self.claude_env_overrides();
        let out = match run_noninteractive_command_with_env(
            bin,
            &["agents", "--json"],
            &env_overrides,
            timeout,
        ) {
            Ok(out) => out,
            Err(err) => {
                return ClaudeAgentsParse::IncompleteOrFailed {
                    active_by_id: HashMap::new(),
                    active_cwds: HashSet::new(),
                    reason: format!("claude agents --json 调用失败：{err}"),
                };
            }
        };

        if !out.success {
            let detail = if !out.stderr.trim().is_empty() {
                normalize_text(&out.stderr)
            } else if !out.stdout.trim().is_empty() {
                normalize_text(&strip_ansi_escapes(&out.stdout))
            } else {
                format!("退出码 {}", out.exit_code.unwrap_or(-1))
            };
            return ClaudeAgentsParse::IncompleteOrFailed {
                active_by_id: HashMap::new(),
                active_cwds: HashSet::new(),
                reason: format!("claude agents --json 失败：{detail}"),
            };
        }

        let parsed = parse_claude_agents_output(&out.stdout);
        if out.stdout_truncated {
            return match parsed {
                ClaudeAgentsParse::EmptyValid => ClaudeAgentsParse::IncompleteOrFailed {
                    active_by_id: HashMap::new(),
                    active_cwds: HashSet::new(),
                    reason: "claude agents --json 输出超过上限被截断".to_string(),
                },
                ClaudeAgentsParse::FullValid {
                    active_by_id,
                    active_cwds,
                }
                | ClaudeAgentsParse::IncompleteOrFailed {
                    active_by_id,
                    active_cwds,
                    ..
                } => ClaudeAgentsParse::IncompleteOrFailed {
                    active_by_id,
                    active_cwds,
                    reason: "claude agents --json 输出超过上限被截断".to_string(),
                },
            };
        }
        if !out.stdout_complete {
            return match parsed {
                ClaudeAgentsParse::IncompleteOrFailed {
                    active_by_id,
                    active_cwds,
                    reason,
                } => ClaudeAgentsParse::IncompleteOrFailed {
                    active_by_id,
                    active_cwds,
                    reason: format!("{reason}（标准输出未完整结束）"),
                },
                other => other,
            };
        }
        parsed
    }

    fn run_claude_command(&self, args: &[&str], preview_project: Option<&Path>) -> ActionResult {
        let Some(ref bin) = self.bin else {
            return ActionResult::err("找不到 claude 命令");
        };

        let env_overrides = self.claude_env_overrides();
        let out = match run_noninteractive_command_with_env(bin, args, &env_overrides, self.timeout)
        {
            Ok(out) => out,
            Err(err) => return ActionResult::err(normalize_text(&strip_ansi_escapes(&err))),
        };

        if out.success {
            if let Some(project) = preview_project
                && (!out.stdout_complete || !preview_matches_project(&out.stdout, project))
            {
                return ActionResult::err("官方预览无法确认选中的项目目录，已中止清理");
            }
            let sanitize = |raw: &str| {
                if preview_project.is_some() {
                    sanitize_multiline_lines(raw)
                } else {
                    normalize_text(&strip_ansi_escapes(raw))
                }
            };
            let stdout_clean = sanitize(&out.stdout);
            let detail = if !stdout_clean.is_empty() {
                stdout_clean
            } else {
                sanitize(&out.stderr)
            };
            ActionResult::ok(detail)
        } else {
            let stderr_clean = normalize_text(&strip_ansi_escapes(&out.stderr));
            let stdout_clean = normalize_text(&strip_ansi_escapes(&out.stdout));
            let detail = if !stderr_clean.is_empty() {
                stderr_clean
            } else if !stdout_clean.is_empty() {
                stdout_clean
            } else {
                format!("claude 返回状态码 {}", out.exit_code.unwrap_or(-1))
            };
            ActionResult::err(detail)
        }
    }

    fn validate_delete_target_path(&self, session: &Session) -> Result<PathBuf, String> {
        let Some(ref path) = session.path else {
            return Err("会话缺少本地文件路径".to_string());
        };

        if path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
            || path
                .to_string_lossy()
                .split(['/', '\\'])
                .any(|seg| seg == "." || seg == "..")
        {
            return Err("目标路径包含非法相对组件，拒绝删除".to_string());
        }

        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            return Err("目标不是 .jsonl 会话文件，拒绝删除".to_string());
        }

        let Some(file_name) = path.file_name() else {
            return Err("目标路径不在 Claude projects/<proj>/ 目录内，拒绝删除".to_string());
        };
        let Some(proj_dir) = path.parent() else {
            return Err("目标路径不在 Claude projects/<proj>/ 目录内，拒绝删除".to_string());
        };
        let Some(proj_name) = proj_dir.file_name() else {
            return Err("目标路径不在 Claude projects/<proj>/ 目录内，拒绝删除".to_string());
        };

        let Ok(expected_projects) = ensure_real_dir(&self.root.join("projects")) else {
            return Err("无法解析 Claude projects 目录".to_string());
        };

        let actual_projects = proj_dir.parent().and_then(|p| ensure_real_dir(p).ok());
        if actual_projects.as_ref() != Some(&expected_projects) {
            return Err("目标路径不在 Claude projects/<proj>/ 目录内，拒绝删除".to_string());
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
            return Err("目标路径不在 Claude projects/<proj>/ 目录内，拒绝删除".to_string());
        }

        let target = expected_proj_dir.join(file_name);
        let meta =
            fs::symlink_metadata(&target).map_err(|err| format!("无法读取会话文件：{err}"))?;

        if meta.file_type().is_symlink() {
            return Err("拒绝删除符号链接".to_string());
        }
        if !meta.is_file() {
            return Err("目标不是普通文件，拒绝删除".to_string());
        }

        let resolved_projects = target
            .canonicalize()
            .ok()
            .and_then(|c| c.parent().and_then(|p| p.parent()).map(Path::to_path_buf));

        if resolved_projects.as_ref() != Some(&expected_projects) {
            return Err("目标路径不在 Claude projects/<proj>/ 目录内，拒绝删除".to_string());
        }

        Ok(target)
    }

    fn delete_one_session(
        &self,
        session: &Session,
        allow_local_delete: bool,
        snapshot: &mut Option<AgentsSnapshot>,
    ) -> ActionResult {
        if !is_safe_session_id(&session.session_id) {
            return ActionResult::err("会话 ID 包含非法字符，拒绝删除");
        }
        if session.runtime_state == SessionRuntimeState::Running {
            return ActionResult::err("会话正在运行，默认禁止删除");
        }
        if !allow_local_delete {
            return ActionResult::err(REFUSE_DEFAULT_DELETE);
        }

        if let Err(msg) = self.validate_delete_target_path(session) {
            return ActionResult::err(msg);
        }

        if self.can_use_claude_cli() {
            let need_reprobe = match snapshot {
                None => true,
                Some(AgentsSnapshot::Full { fetched_at, .. })
                | Some(AgentsSnapshot::IncompleteOrFailed { fetched_at, .. }) => {
                    fetched_at.elapsed() >= REPROBE_TTL
                }
            };
            if need_reprobe {
                *snapshot = Some(
                    match self.probe_claude_agents(reprobe_timeout(self.timeout)) {
                        ClaudeAgentsParse::EmptyValid => AgentsSnapshot::Full {
                            fetched_at: Instant::now(),
                            active_by_id: HashMap::new(),
                        },
                        ClaudeAgentsParse::FullValid { active_by_id, .. } => AgentsSnapshot::Full {
                            fetched_at: Instant::now(),
                            active_by_id,
                        },
                        ClaudeAgentsParse::IncompleteOrFailed {
                            active_by_id,
                            active_cwds,
                            reason,
                        } => AgentsSnapshot::IncompleteOrFailed {
                            fetched_at: Instant::now(),
                            active_by_id,
                            active_cwds,
                            reason,
                        },
                    },
                );
            }

            match snapshot {
                Some(AgentsSnapshot::Full { active_by_id, .. }) => {
                    if active_by_id.contains_key(&session.session_id) {
                        return ActionResult::err("会话正在运行，已中止删除");
                    }
                }
                Some(AgentsSnapshot::IncompleteOrFailed {
                    active_by_id,
                    active_cwds,
                    reason,
                    ..
                }) => {
                    if active_by_id.contains_key(&session.session_id) {
                        return ActionResult::err("会话正在运行，已中止删除");
                    }
                    if is_absolute_or_tilde(&session.cwd)
                        && active_cwds.contains(&canonical_directory(Path::new(&session.cwd)))
                    {
                        return ActionResult::err(
                            "检测到同一工作目录存在运行中的 Claude 会话，已中止删除",
                        );
                    }
                    if session.runtime_state != SessionRuntimeState::Unknown {
                        return ActionResult::err(format!(
                            "删除前实时状态复核失败，已中止：{reason}"
                        ));
                    }
                }
                None => unreachable!("snapshot populated above"),
            }
        }

        // Re-verify containment right before unlinking to prevent symlink-swap TOCTOU during probe.
        let target = match self.validate_delete_target_path(session) {
            Ok(target) => target,
            Err(msg) => return ActionResult::err(msg),
        };

        match fs::remove_file(&target) {
            Ok(()) => ActionResult::ok(""),
            Err(err) => ActionResult::err(err.to_string()),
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
        let files = scan_projects_dir(&self.root, progress);

        let mut rows: HashMap<String, Session> = HashMap::new();
        let can_resume = self.cli_root_consistent();

        for file in files {
            let cwd = file.info.cwd.unwrap_or_default();
            if let Some(target_dir) = dir_ref
                && (!is_absolute_or_tilde(&cwd)
                    || canonical_directory(Path::new(&cwd)) != target_dir)
            {
                continue;
            }

            let updated = file
                .info
                .updated
                .or_else(|| file.file_meta.modified().ok().map(DateTime::<Utc>::from))
                .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).unwrap());

            let candidate = Session {
                dsh: None,
                source: ProviderKind::Claude,
                updated,
                state: "local".to_string(),
                status: "unknown".to_string(),
                runtime_state: SessionRuntimeState::Unknown,
                can_resume,
                has_official_delete: false,
                has_local_delete: true,
                is_current_dir: false,
                session_id: file.session_id.clone(),
                size_bytes: Some(file.file_meta.len()),
                size_error: None,
                title: file.info.title.unwrap_or_else(|| DEFAULT_TITLE.to_string()),
                cwd,
                path: Some(file.file_path),
            };

            let replace = rows
                .get(&file.session_id)
                .is_none_or(|existing| candidate.updated > existing.updated);
            if replace {
                rows.insert(file.session_id, candidate);
            }
        }

        let mut fallback_note: Option<String> = None;
        if !rows.is_empty() {
            if !self.cli_root_consistent() {
                fallback_note = Some(
                    "当前浏览的数据目录与 Claude CLI 配置目录不一致；请设置匹配的 CLAUDE_CONFIG_DIR 以启用状态探测与恢复"
                        .to_string(),
                );
            } else if self.bin.is_some() {
                progress("正在通过 claude agents 查询会话运行状态".to_string());
                match self.probe_claude_agents(probe_timeout(self.timeout)) {
                    ClaudeAgentsParse::EmptyValid => {
                        for session in rows.values_mut() {
                            session.runtime_state = SessionRuntimeState::Idle;
                            session.status = "idle".to_string();
                        }
                    }
                    ClaudeAgentsParse::FullValid { active_by_id, .. } => {
                        for session in rows.values_mut() {
                            if let Some(status) = active_by_id.get(&session.session_id) {
                                session.runtime_state = SessionRuntimeState::Running;
                                session.status = status.clone();
                            } else {
                                session.runtime_state = SessionRuntimeState::Idle;
                                session.status = "idle".to_string();
                            }
                        }
                    }
                    ClaudeAgentsParse::IncompleteOrFailed {
                        active_by_id,
                        reason,
                        ..
                    } => {
                        for session in rows.values_mut() {
                            if let Some(status) = active_by_id.get(&session.session_id) {
                                session.runtime_state = SessionRuntimeState::Running;
                                session.status = status.clone();
                            } else {
                                session.runtime_state = SessionRuntimeState::Unknown;
                                session.status = "unknown".to_string();
                            }
                        }
                        fallback_note = Some(reason);
                    }
                }
            } else {
                fallback_note = Some("未找到 claude 命令，无法探测实时运行状态".to_string());
            }
        }

        let mut sessions: Vec<Session> = rows.into_values().collect();
        sessions.sort_by_key(|s| std::cmp::Reverse(s.updated));
        DiscoveryResult {
            unreadable_root: None,
            sessions,
            fallback_note,
        }
    }

    fn delete_session(&self, session: &Session, allow_local_delete: bool) -> ActionResult {
        self.delete_sessions(std::slice::from_ref(session), allow_local_delete)
            .into_iter()
            .next()
            .expect("single-session slice always yields one result")
    }

    fn delete_sessions(&self, sessions: &[Session], allow_local_delete: bool) -> Vec<ActionResult> {
        let mut snapshot: Option<AgentsSnapshot> = None;
        sessions
            .iter()
            .map(|session| self.delete_one_session(session, allow_local_delete, &mut snapshot))
            .collect()
    }

    fn toggle_archive(&self, _session: &Session) -> ActionResult {
        ActionResult::err("Claude Code 不支持归档或取消归档会话")
    }

    fn resume_command(&self, session: &Session) -> Result<Vec<String>, String> {
        if !is_safe_session_id(&session.session_id) {
            return Err("会话 ID 包含非法字符，拒绝恢复".to_string());
        }
        if !self.cli_root_consistent() {
            return Err(
                "当前浏览的数据目录与 Claude CLI 配置目录不一致，拒绝调用 claude 恢复会话；请设置匹配的 CLAUDE_CONFIG_DIR"
                    .to_string(),
            );
        }
        if !session.can_resume {
            return Err("当前会话不支持恢复".to_string());
        }
        let Some(ref bin) = self.bin else {
            return Err("找不到 claude 命令".to_string());
        };
        Ok(vec![
            bin.to_string_lossy().into_owned(),
            "--resume".to_string(),
            session.session_id.clone(),
        ])
    }

    fn resume_env(&self) -> Vec<(String, PathBuf)> {
        if self.needs_expanded_claude_config_dir() {
            vec![("CLAUDE_CONFIG_DIR".to_string(), self.root.clone())]
        } else {
            Vec::new()
        }
    }

    fn session_preview(&self, session: &Session, max_messages: usize) -> Vec<PreviewMessage> {
        if max_messages == 0 || !is_safe_session_id(&session.session_id) {
            return Vec::new();
        }
        let Some(ref path) = session.path else {
            return Vec::new();
        };
        let Ok(lines) = read_bounded_preview_lines(path) else {
            return Vec::new();
        };
        collect_preview_messages(lines, max_messages, parse_claude_preview_line)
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
                action: if complete {
                    action
                } else {
                    "只读".to_string()
                },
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

    fn purge_project(&self, project_dir: &Path, target_path: &str, dry_run: bool) -> ActionResult {
        if !is_valid_purge_cwd(target_path) {
            return ActionResult::err("缺少可清理的项目路径或路径无效");
        }
        if !self.cli_root_consistent() {
            return ActionResult::err(
                "当前浏览的数据目录与 Claude CLI 配置目录不一致；请设置匹配的 CLAUDE_CONFIG_DIR 后再执行 purge",
            );
        }
        if self.bin.is_none() {
            return ActionResult::err("找不到 claude 命令");
        }

        let Ok(projects) = ensure_real_dir(&self.root.join("projects")) else {
            return ActionResult::err("无法确认 Claude projects 目录");
        };
        let Ok(selected) = ensure_real_dir(project_dir) else {
            return ActionResult::err("无法确认选中的 Claude 项目目录");
        };
        if selected.parent() != Some(projects.as_path())
            || resolve_project_purge_target(&selected).as_deref() != Some(target_path)
        {
            return ActionResult::err("项目路径不匹配或已变化，请刷新后重试");
        }

        // Re-check the CLI's actual target after confirmation, not only when opening the dialog.
        let preview =
            self.run_claude_command(&["purge", "--dry-run", target_path], Some(&selected));
        if dry_run || !preview.ok {
            return preview;
        }
        let target_canon = canonical_directory(Path::new(target_path));
        let Ok(project_session_ids) = collect_project_session_ids(&selected) else {
            return ActionResult::err("无法复核项目会话，已中止清理");
        };
        let (active_by_id, active_cwds) = match self
            .probe_claude_agents(reprobe_timeout(self.timeout))
        {
            ClaudeAgentsParse::EmptyValid => (HashMap::new(), HashSet::new()),
            ClaudeAgentsParse::FullValid {
                active_by_id,
                active_cwds,
            } => (active_by_id, active_cwds),
            ClaudeAgentsParse::IncompleteOrFailed { reason, .. } => {
                return ActionResult::err(format!("purge 前实时状态探测失败，已中止：{reason}"));
            }
        };

        if active_cwds.contains(&target_canon) {
            return ActionResult::err(
                "检测到目标项目存在正在运行的 Claude 会话（匹配工作目录），已拒绝执行 purge",
            );
        }
        if project_session_ids
            .iter()
            .any(|sid| active_by_id.contains_key(sid))
        {
            return ActionResult::err(
                "检测到目标项目存在正在运行的 Claude 会话（匹配会话 ID），已拒绝执行 purge",
            );
        }

        self.run_claude_command(&["purge", "--yes", target_path], None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs::File;
    use std::io::Write;
    use tempfile::TempDir;

    fn noop_progress(_msg: String) {}

    fn make_session(id: &str, path: Option<PathBuf>) -> Session {
        Session {
            dsh: None,
            source: ProviderKind::Claude,
            updated: DateTime::<Utc>::from_timestamp(100, 0).unwrap(),
            state: "local".to_string(),
            status: "unknown".to_string(),
            runtime_state: SessionRuntimeState::Unknown,
            can_resume: true,
            has_official_delete: false,
            has_local_delete: true,
            is_current_dir: false,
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

        let provider =
            ClaudeProvider::with_config(root.path().to_path_buf(), None, Duration::from_secs(5));
        let result = provider.discover_sessions(None, &noop_progress);
        assert!(result.fallback_note.is_some());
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
        assert_eq!(s1.runtime_state, SessionRuntimeState::Unknown);
        assert!(!s1.can_resume);
        assert!(!s1.has_official_delete);
        assert!(s1.has_local_delete);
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
        let cli_provider = ClaudeProvider::with_test_cli_config(
            root.path().to_path_buf(),
            Some(PathBuf::from("/usr/local/bin/claude")),
            Duration::from_secs(5),
            true,
        );

        let caps = provider.capabilities();
        assert!(!caps.can_archive);
        assert!(!caps.can_delete_official);
        assert!(caps.can_delete_local);
        assert!(caps.can_resume);
        assert!(caps.can_purge_project);

        let valid_session = make_session("sess-valid", Some(valid_jsonl.clone()));
        assert_eq!(
            cli_provider.resume_command(&valid_session).unwrap(),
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

        let provider_no_bin =
            ClaudeProvider::with_config(root.path().to_path_buf(), None, Duration::from_secs(5));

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

        assert!(
            !provider_no_bin
                .purge_project(&proj_with_cwd, "/tmp/my-repo", true)
                .ok
        );
        assert!(
            !provider_no_bin
                .purge_project(&proj_with_cwd, "   ", true)
                .ok
        );
        assert!(
            !provider_no_bin
                .purge_project(&proj_with_cwd, "--help", true)
                .ok
        );
        assert!(
            !provider_no_bin
                .purge_project(&proj_with_cwd, "relative/repo", true)
                .ok
        );
        assert!(
            provider_no_bin
                .resume_command(&make_session("s1", None))
                .is_err()
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let log_file = root.path().join("claude_calls.log");
            let fake_cli = root.path().join("fake-claude.sh");
            let script = format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$*\" >> {log:?}\n\
                 if [ \"$1\" = \"agents\" ] && [ \"$2\" = \"--json\" ]; then\n\
                   printf '[]\\n'\n\
                   exit 0\n\
                 fi\n\
                 if [ \"$2\" = \"--dry-run\" ] && [ \"$3\" = \"/tmp/fail-repo\" ]; then\n\
                   echo \"dry-run error: unsupported\" >&2\n\
                   exit 2\n\
                 fi\n\
                 if [ \"$2\" = \"--dry-run\" ]; then\n\
                   echo \"  dir:    {proj}\"; echo \"Would purge 3 sessions for $3\"\n\
                   exit 0\n\
                 fi\n\
                 if [ \"$2\" = \"--yes\" ]; then\n\
                   echo \"Purged 3 sessions for $3\"\n\
                   exit 0\n\
                 fi\n\
                 exit 1\n",
                proj = proj_with_cwd.display(),
                log = log_file.to_string_lossy(),
            );
            fs::write(&fake_cli, script).unwrap();
            let mut perms = fs::metadata(&fake_cli).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&fake_cli, perms).unwrap();

            let provider = ClaudeProvider::with_test_cli_config(
                root.path().to_path_buf(),
                Some(fake_cli),
                Duration::from_secs(5),
                true,
            );

            let dry_res = provider.purge_project(&proj_with_cwd, "/tmp/my-repo", true);
            assert!(dry_res.ok, "dry-run failed: {}", dry_res.detail);
            assert!(
                dry_res
                    .detail
                    .contains("Would purge 3 sessions for /tmp/my-repo")
            );

            let exec_res = provider.purge_project(&proj_with_cwd, "/tmp/my-repo", false);
            assert!(exec_res.ok, "purge --yes failed: {}", exec_res.detail);
            assert!(
                exec_res
                    .detail
                    .contains("Purged 3 sessions for /tmp/my-repo")
            );

            let failed_dry = provider.run_claude_command(
                &["purge", "--dry-run", "/tmp/fail-repo"],
                Some(&proj_with_cwd),
            );
            assert!(!failed_dry.ok);
            assert!(failed_dry.detail.contains("dry-run error: unsupported"));

            assert!(!provider.purge_project(&proj_with_cwd, "--help", true).ok);
            assert!(
                !provider
                    .purge_project(&proj_with_cwd, "relative/repo", false)
                    .ok
            );

            let logged = fs::read_to_string(&log_file).unwrap();
            let lines: Vec<&str> = logged.lines().collect();
            assert_eq!(
                lines,
                vec![
                    "purge --dry-run /tmp/my-repo",
                    "purge --dry-run /tmp/my-repo",
                    "agents --json",
                    "purge --yes /tmp/my-repo",
                    "purge --dry-run /tmp/fail-repo",
                ]
            );
        }
    }

    #[cfg(unix)]
    fn write_executable_script(dir: &TempDir, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.path().join(name);
        fs::write(&script, body).unwrap();
        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();
        script
    }

    #[cfg(unix)]
    #[test]
    fn test_claude_agents_fail_closed_denylist_and_three_states() {
        let root = TempDir::new().unwrap();
        let projects = root.path().join("projects");
        let proj = projects.join("-tmp-demo");
        fs::create_dir_all(&proj).unwrap();

        let bin_dir = TempDir::new().unwrap();
        let called_flag = bin_dir.path().join("agents-called");
        let mode_file = bin_dir.path().join("mode");
        let fake_claude = write_executable_script(
            &bin_dir,
            "fake-claude-agents.sh",
            &format!(
                r#"#!/bin/sh
echo x >> "{called}"
mode=$(cat "{mode}")
if [ "$1" = "agents" ] && [ "$2" = "--json" ]; then
    if [ "$mode" = "empty" ]; then
        printf '[]\n'
        exit 0
    fi
    if [ "$mode" = "full_denylist" ]; then
        printf '[{{"sessionId":"s-nostatus"}},{{"session_id":"s-idle-status","status":"idle"}},{{"id":"s-completed","status":"completed"}},{{"sessionId":"s-not-running","running":false}},{{"sessionId":"s-inactive","active":false}},{{"sessionId":"s-mono","status":"completed"}},{{"sessionId":"s-mono"}}]\n'
        exit 0
    fi
    if [ "$mode" = "incomplete" ]; then
        printf '[{{"sessionId":"s-nostatus"}},{{"cwd":"/tmp/no-id"}}]\n'
        exit 0
    fi
    if [ "$mode" = "invalid_json" ]; then
        printf 'not-json\n'
        printf '[]\n' >&2
        exit 0
    fi
    if [ "$mode" = "exit1" ]; then
        printf '[]\n' >&2
        exit 1
    fi
fi
exit 1
"#,
                called = called_flag.display(),
                mode = mode_file.display(),
            ),
        );

        let provider = ClaudeProvider::with_test_cli_config(
            root.path().to_path_buf(),
            Some(fake_claude),
            Duration::from_secs(5),
            true,
        );

        // 1. Zero .jsonl files in projects/ -> does NOT spawn `claude agents`.
        fs::write(&mode_file, "empty").unwrap();
        let zero_disc = provider.discover_sessions(None, &noop_progress);
        assert!(zero_disc.sessions.is_empty());
        assert!(zero_disc.fallback_note.is_none());
        assert!(!called_flag.exists());

        // Seed local .jsonl sessions.
        for id in [
            "s-nostatus",
            "s-idle-status",
            "s-completed",
            "s-not-running",
            "s-inactive",
            "s-mono",
            "s-unlisted",
        ] {
            fs::write(
                proj.join(format!("{id}.jsonl")),
                format!(
                    "{}\n",
                    json!({ "type": "user", "sessionId": id, "message": { "content": id } })
                ),
            )
            .unwrap();
        }

        // 2. `[]` -> EmptyValid -> all local sessions become Idle.
        fs::write(&mode_file, "empty").unwrap();
        let empty_disc = provider.discover_sessions(None, &noop_progress);
        assert!(empty_disc.fallback_note.is_none());
        assert_eq!(empty_disc.sessions.len(), 7);
        assert!(called_flag.exists());
        for s in &empty_disc.sessions {
            assert_eq!(s.runtime_state, SessionRuntimeState::Idle);
            assert_eq!(s.status, "idle");
            assert!(s.can_resume);
            assert!(!s.has_official_delete);
            assert!(s.has_local_delete);
        }

        // 3. FullValid with denylist (missing status / status:"idle" -> Running; completed/running:false/active:false -> Idle; monotonic merge -> Running).
        fs::write(&mode_file, "full_denylist").unwrap();
        let full_disc = provider.discover_sessions(None, &noop_progress);
        assert!(full_disc.fallback_note.is_none());
        let by_id: HashMap<&str, &Session> = full_disc
            .sessions
            .iter()
            .map(|s| (s.session_id.as_str(), s))
            .collect();
        assert_eq!(
            by_id["s-nostatus"].runtime_state,
            SessionRuntimeState::Running
        );
        assert_eq!(
            by_id["s-idle-status"].runtime_state,
            SessionRuntimeState::Running
        );
        assert_ne!(by_id["s-idle-status"].status, "idle");
        assert_eq!(by_id["s-mono"].runtime_state, SessionRuntimeState::Running);
        assert_eq!(
            by_id["s-completed"].runtime_state,
            SessionRuntimeState::Idle
        );
        assert_eq!(
            by_id["s-not-running"].runtime_state,
            SessionRuntimeState::Idle
        );
        assert_eq!(by_id["s-inactive"].runtime_state, SessionRuntimeState::Idle);
        assert_eq!(by_id["s-unlisted"].runtime_state, SessionRuntimeState::Idle);

        // 4. Incomplete array (1 valid active + 1 active missing sessionId) -> IncompleteOrFailed:
        // extracted ID -> Running, unmatched local sessions -> Unknown (NEVER Idle!) + fallback_note.
        fs::write(&mode_file, "incomplete").unwrap();
        let inc_disc = provider.discover_sessions(None, &noop_progress);
        assert!(inc_disc.fallback_note.is_some());
        let inc_by_id: HashMap<&str, &Session> = inc_disc
            .sessions
            .iter()
            .map(|s| (s.session_id.as_str(), s))
            .collect();
        assert_eq!(
            inc_by_id["s-nostatus"].runtime_state,
            SessionRuntimeState::Running
        );
        assert_eq!(
            inc_by_id["s-unlisted"].runtime_state,
            SessionRuntimeState::Unknown
        );
        assert_eq!(
            inc_by_id["s-completed"].runtime_state,
            SessionRuntimeState::Unknown
        );

        // 5. Invalid JSON on stdout (even if stderr has `[]`) -> IncompleteOrFailed -> all Unknown + fallback_note.
        fs::write(&mode_file, "invalid_json").unwrap();
        let inv_disc = provider.discover_sessions(None, &noop_progress);
        assert!(inv_disc.fallback_note.is_some());
        for s in &inv_disc.sessions {
            assert_eq!(s.runtime_state, SessionRuntimeState::Unknown);
        }

        // 6. Exit 1 (even if stderr has `[]`) -> IncompleteOrFailed -> all Unknown + fallback_note.
        fs::write(&mode_file, "exit1").unwrap();
        let exit1_disc = provider.discover_sessions(None, &noop_progress);
        assert!(exit1_disc.fallback_note.is_some());
        for s in &exit1_disc.sessions {
            assert_eq!(s.runtime_state, SessionRuntimeState::Unknown);
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_claude_root_consistency_blocks_agents_purge_and_resume() {
        use std::ffi::OsStr;

        let root = TempDir::new().unwrap();
        let proj = root.path().join("projects").join("-tmp-repo");
        fs::create_dir_all(&proj).unwrap();
        let repo = TempDir::new().unwrap();
        let repo_str = repo.path().to_string_lossy().into_owned();
        fs::write(
            proj.join("s1.jsonl"),
            format!(
                "{}\n",
                json!({ "type": "user", "sessionId": "s1", "cwd": repo_str })
            ),
        )
        .unwrap();

        let bin_dir = TempDir::new().unwrap();
        let touched = bin_dir.path().join("cli-was-called");
        let sentinel_claude = write_executable_script(
            &bin_dir,
            "sentinel-claude.sh",
            &format!("#!/bin/sh\ntouch \"{}\"\nexit 0\n", touched.display()),
        );

        // `with_config` defaults cli_enabled_for_test = false so mismatched custom root blocks CLI calls.
        let mismatched = ClaudeProvider::with_config(
            root.path().to_path_buf(),
            Some(sentinel_claude.clone()),
            Duration::from_secs(5),
        );
        let disc = mismatched.discover_sessions(None, &noop_progress);
        assert_eq!(disc.sessions.len(), 1);
        assert!(disc.fallback_note.is_some());
        let sess = &disc.sessions[0];
        assert_eq!(sess.runtime_state, SessionRuntimeState::Unknown);
        assert!(!sess.can_resume);
        assert!(!sess.has_official_delete);
        assert!(sess.has_local_delete);

        let resume_err = mismatched.resume_command(sess).unwrap_err();
        assert!(resume_err.contains("CLAUDE_CONFIG_DIR"));

        let dry_purge = mismatched.purge_project(&proj, &repo_str, true);
        assert!(!dry_purge.ok);
        assert!(dry_purge.detail.contains("CLAUDE_CONFIG_DIR"));

        let yes_purge = mismatched.purge_project(&proj, &repo_str, false);
        assert!(!yes_purge.ok);
        assert!(yes_purge.detail.contains("CLAUDE_CONFIG_DIR"));
        assert!(
            !touched.exists(),
            "claude CLI must never be invoked on mismatched root"
        );

        // Also verify `CLAUDE_HOME` != `CLAUDE_CONFIG_DIR` vs matching `CLAUDE_CONFIG_DIR` root resolution.
        let other_dir = TempDir::new().unwrap();
        let env_mismatch = ClaudeProvider::from_test_env(
            Some(root.path().as_os_str()),
            Some(other_dir.path().as_os_str()),
            Some(sentinel_claude.clone()),
        );
        assert!(!env_mismatch.cli_root_consistent());
        assert!(!env_mismatch.purge_project(&proj, &repo_str, true).ok);
        assert!(!touched.exists());

        let env_match_config = ClaudeProvider::from_test_env(
            None,
            Some(root.path().as_os_str()),
            Some(sentinel_claude.clone()),
        );
        assert!(env_match_config.cli_root_consistent());
        assert_eq!(
            canonical_directory(&env_match_config.root_dir()),
            canonical_directory(root.path())
        );

        let env_match_both = ClaudeProvider::from_test_env(
            Some(root.path().as_os_str()),
            Some(root.path().as_os_str()),
            Some(sentinel_claude),
        );
        assert!(env_match_both.cli_root_consistent());

        // `~` expansion check for effective_claude_cli_root_from.
        let tilde_resolved = effective_claude_cli_root_from(Some(OsStr::new("~/.claude-custom")));
        assert!(!tilde_resolved.starts_with("~"));
        assert!(tilde_resolved.ends_with(".claude-custom"));
    }

    #[cfg(unix)]
    #[test]
    fn test_claude_delete_sessions_reprobe_and_unknown_policy() {
        let root = TempDir::new().unwrap();
        let proj = root.path().join("projects").join("-tmp-del");
        fs::create_dir_all(&proj).unwrap();

        let p_run = proj.join("s-now-running.jsonl");
        let p_idle_ok = proj.join("s-idle-ok.jsonl");
        let p_idle_fail = proj.join("s-idle-fail.jsonl");
        let p_unk_fail = proj.join("s-unknown-fail.jsonl");
        let p_unk_run = proj.join("s-unknown-running.jsonl");
        for (p, id) in [
            (&p_run, "s-now-running"),
            (&p_idle_ok, "s-idle-ok"),
            (&p_idle_fail, "s-idle-fail"),
            (&p_unk_fail, "s-unknown-fail"),
            (&p_unk_run, "s-unknown-running"),
        ] {
            fs::write(p, format!("{}\n", json!({ "sessionId": id }))).unwrap();
        }

        let bin_dir = TempDir::new().unwrap();
        let count_file = bin_dir.path().join("agents-count");
        let mode_file = bin_dir.path().join("mode");
        let fake_claude = write_executable_script(
            &bin_dir,
            "fake-claude-reprobe.sh",
            &format!(
                r#"#!/bin/sh
if [ "$1" = "agents" ] && [ "$2" = "--json" ]; then
    echo x >> "{count}"
    mode=$(cat "{mode}")
    if [ "$mode" = "running_check" ]; then
        printf '[{{"sessionId":"s-now-running","status":"idle"}}]\n'
        exit 0
    fi
    if [ "$mode" = "fail" ]; then
        echo "agent probe error" >&2
        exit 1
    fi
    if [ "$mode" = "incomplete_with_running" ]; then
        printf '[{{"sessionId":"s-unknown-running"}},{{"cwd":"/tmp/no-id"}}]\n'
        exit 0
    fi
fi
exit 1
"#,
                count = count_file.display(),
                mode = mode_file.display(),
            ),
        );

        let make_state_session =
            |id: &str, path: &Path, runtime_state: SessionRuntimeState| Session {
                runtime_state,
                status: runtime_state.as_str().to_string(),
                ..make_session(id, Some(path.to_path_buf()))
            };

        let provider = ClaudeProvider::with_test_cli_config(
            root.path().to_path_buf(),
            Some(fake_claude),
            Duration::from_secs(5),
            true,
        );

        // 1. Live `claude agents --json` showing session now Running aborts deletion,
        // while Idle non-running session succeeds, probing once within REPROBE_TTL.
        fs::write(&mode_file, "running_check").unwrap();
        let res_a = provider.delete_sessions(
            &[
                make_state_session("s-now-running", &p_run, SessionRuntimeState::Idle),
                make_state_session("s-idle-ok", &p_idle_ok, SessionRuntimeState::Idle),
            ],
            true,
        );
        assert_eq!(res_a.len(), 2);
        assert!(!res_a[0].ok);
        assert!(res_a[0].detail.contains("运行"));
        assert!(
            res_a[1].ok,
            "expected s-idle-ok deleted, got: {}",
            res_a[1].detail
        );
        assert!(p_run.exists());
        assert!(!p_idle_ok.exists());
        assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 1);

        // 2. Probe failure on Idle fails closed (aborts delete);
        // probe failure on Unknown proceeds with local containment delete.
        fs::write(&count_file, "").unwrap();
        fs::write(&mode_file, "fail").unwrap();
        let res_b = provider.delete_sessions(
            &[
                make_state_session("s-idle-fail", &p_idle_fail, SessionRuntimeState::Idle),
                make_state_session("s-unknown-fail", &p_unk_fail, SessionRuntimeState::Unknown),
            ],
            true,
        );
        assert_eq!(res_b.len(), 2);
        assert!(!res_b[0].ok);
        assert!(p_idle_fail.exists());
        assert!(
            res_b[1].ok,
            "expected Unknown session deleted on probe failure, got: {}",
            res_b[1].detail
        );
        assert!(!p_unk_fail.exists());
        assert_eq!(fs::read_to_string(&count_file).unwrap().lines().count(), 1);

        // 3. Even on Unknown session, if incomplete probe extracted its ID as active, abort delete!
        fs::write(&mode_file, "incomplete_with_running").unwrap();
        let res_c = provider.delete_session(
            &make_state_session(
                "s-unknown-running",
                &p_unk_run,
                SessionRuntimeState::Unknown,
            ),
            true,
        );
        assert!(!res_c.ok);
        assert!(p_unk_run.exists());
    }

    #[cfg(unix)]
    #[test]
    fn test_claude_purge_project_blocks_running_by_cwd_or_session_id_and_fails_closed() {
        let root = TempDir::new().unwrap();
        let proj = root.path().join("projects").join("-tmp-purge-proj");
        fs::create_dir_all(&proj).unwrap();

        let target_repo = TempDir::new().unwrap();
        let target_repo_str = target_repo.path().to_string_lossy().into_owned();
        let other_repo = TempDir::new().unwrap();
        let other_repo_str = other_repo.path().to_string_lossy().into_owned();

        fs::write(
            proj.join("s1.jsonl"),
            format!(
                "{}\n",
                json!({ "sessionId": "proj-sess-1", "cwd": target_repo_str })
            ),
        )
        .unwrap();
        fs::write(
            proj.join("s2.jsonl"),
            format!("{}\n", json!({ "sessionId": "proj-sess-2" })),
        )
        .unwrap();

        let bin_dir = TempDir::new().unwrap();
        let purge_log = bin_dir.path().join("purge-calls.log");
        let mode_file = bin_dir.path().join("mode");
        let fake_claude = write_executable_script(
            &bin_dir,
            "fake-claude-purge-guard.sh",
            &format!(
                r#"#!/bin/sh
mode=$(cat "{mode}")
if [ "$1" = "agents" ] && [ "$2" = "--json" ]; then
    if [ "$mode" = "match_cwd" ]; then
        printf '[{{"sessionId":"unrelated-id","cwd":"{target_repo}"}}]\n'
        exit 0
    fi
    if [ "$mode" = "match_sid" ]; then
        printf '[{{"sessionId":"proj-sess-2","cwd":"{other_repo}"}}]\n'
        exit 0
    fi
    if [ "$mode" = "fail" ]; then
        echo "probe failed" >&2
        exit 1
    fi
    if [ "$mode" = "incomplete" ]; then
        printf '[{{"sessionId":"other","cwd":"{other_repo}"}},{{"cwd":"{other_repo}"}}]\n'
        exit 0
    fi
    if [ "$mode" = "completed_only" ]; then
        printf '[{{"sessionId":"proj-sess-1","cwd":"{target_repo}","status":"completed"}}]\n'
        exit 0
    fi
fi
if [ "$1" = "purge" ]; then
    echo "$*" >> "{log}"
    echo "  dir:    {project}"
    echo "ok $*"
    exit 0
fi
exit 1
"#,
                mode = mode_file.display(),
                project = proj.display(),
                log = purge_log.display(),
                target_repo = target_repo_str,
                other_repo = other_repo_str,
            ),
        );

        let provider = ClaudeProvider::with_test_cli_config(
            root.path().to_path_buf(),
            Some(fake_claude),
            Duration::from_secs(5),
            true,
        );

        // dry_run still allowed even when active agent exists.
        fs::write(&mode_file, "match_cwd").unwrap();
        let dry_res = provider.purge_project(&proj, &target_repo_str, true);
        assert!(dry_res.ok, "dry-run failed: {}", dry_res.detail);

        // --yes blocked by active agent matching project cwd.
        let block_cwd = provider.purge_project(&proj, &target_repo_str, false);
        assert!(!block_cwd.ok);

        // --yes blocked by active agent matching .jsonl sessionId inside project dir.
        fs::write(&mode_file, "match_sid").unwrap();
        let block_sid = provider.purge_project(&proj, &target_repo_str, false);
        assert!(!block_sid.ok);

        // --yes fails closed on probe exit 1 or incomplete JSON.
        fs::write(&mode_file, "fail").unwrap();
        assert!(!provider.purge_project(&proj, &target_repo_str, false).ok);

        fs::write(&mode_file, "incomplete").unwrap();
        assert!(!provider.purge_project(&proj, &target_repo_str, false).ok);

        // None of the blocked --yes attempts invoked `claude purge --yes`.
        let log_before = fs::read_to_string(&purge_log).unwrap_or_default();
        assert!(!log_before.contains("--yes"));

        // When live probe returns completed-only (or []), --yes executes.
        fs::write(&mode_file, "completed_only").unwrap();
        let ok_res = provider.purge_project(&proj, &target_repo_str, false);
        assert!(ok_res.ok, "expected purge --yes ok, got: {}", ok_res.detail);
        let log_after = fs::read_to_string(&purge_log).unwrap();
        assert!(log_after.contains(&format!("purge --yes {target_repo_str}")));
    }

    #[test]
    fn test_claude_session_preview_bounded() {
        let root = TempDir::new().unwrap();
        let proj = root.path().join("projects").join("-tmp-prev");
        fs::create_dir_all(&proj).unwrap();

        let repo = TempDir::new().unwrap();
        let repo_str = repo.path().to_string_lossy().into_owned();
        let jsonl = proj.join("sess-prev.jsonl");
        let mut f = File::create(&jsonl).unwrap();

        // isMeta user message must be skipped in preview.
        writeln!(
            f,
            "{}",
            json!({
                "type": "user",
                "isMeta": true,
                "message": { "role": "user", "content": "Caveat: meta injected" }
            })
        )
        .unwrap();
        // First non-isMeta user message (inside head 256 KiB window).
        writeln!(
            f,
            "{}",
            json!({
                "type": "user",
                "message": {
                    "role": "user",
                    "content": [
                        { "type": "tool_result", "content": "ignore tool result" },
                        { "type": "text", "text": "First user prompt" }
                    ]
                }
            })
        )
        .unwrap();
        // > 512 KiB oversized line in the middle: both bounded scan and bounded preview must skip it.
        writeln!(
            f,
            "{}",
            json!({
                "type": "assistant",
                "message": { "role": "assistant", "content": "A".repeat(700 * 1024) }
            })
        )
        .unwrap();
        // Metadata appears AFTER the > 512 KiB line so discovery/purge scan must survive it.
        writeln!(
            f,
            "{}",
            json!({
                "type": "system",
                "sessionId": "sess-prev",
                "cwd": repo_str,
                "timestamp": "2026-12-14T12:00:00Z"
            })
        )
        .unwrap();
        // Padding lines plus > 256 KiB line to exercise bounded tail window.
        writeln!(
            f,
            "{}",
            json!({
                "type": "assistant",
                "message": { "role": "assistant", "content": "B".repeat(300 * 1024) }
            })
        )
        .unwrap();
        let padding = json!({
            "type": "assistant",
            "message": { "role": "assistant", "content": "C".repeat(4000) }
        })
        .to_string();
        for _ in 0..80 {
            writeln!(f, "{padding}").unwrap();
        }
        // Tool-only / thinking-only messages must be skipped.
        writeln!(
            f,
            "{}",
            json!({
                "type": "assistant",
                "message": {
                    "role": "assistant",
                    "content": [
                        { "type": "thinking", "thinking": "internal reasoning" },
                        { "type": "tool_use", "name": "Read", "input": {} }
                    ]
                }
            })
        )
        .unwrap();
        // Final user + assistant text blocks.
        writeln!(
            f,
            "{}",
            json!({
                "type": "user",
                "message": { "role": "user", "content": "Follow-up user question" }
            })
        )
        .unwrap();
        writeln!(
            f,
            "{}",
            json!({
                "type": "assistant",
                "message": {
                    "role": "assistant",
                    "content": [
                        { "type": "thinking", "thinking": "hidden" },
                        { "type": "text", "text": "Final assistant reply" }
                    ]
                }
            })
        )
        .unwrap();

        let provider =
            ClaudeProvider::with_config(root.path().to_path_buf(), None, Duration::from_secs(5));

        // Bounded discovery scan skipped >512 KiB line and still extracted sessionId + cwd + title.
        let disc = provider.discover_sessions(None, &noop_progress);
        assert_eq!(disc.sessions.len(), 1);
        assert_eq!(disc.sessions[0].session_id, "sess-prev");
        assert_eq!(disc.sessions[0].cwd, repo_str);
        assert_eq!(disc.sessions[0].title, "First user prompt");
        assert_eq!(
            resolve_project_purge_target(&proj).as_deref(),
            Some(repo_str.as_str())
        );

        // Bounded preview extracts first non-isMeta user + recent turns without OOM.
        let sess = make_session("sess-prev", Some(jsonl.clone()));
        let preview = provider.session_preview(&sess, 4);
        assert_eq!(preview.len(), 4);
        assert_eq!(preview[0].role, "用户");
        assert_eq!(preview[0].text, "First user prompt");
        assert_eq!(preview[2].role, "用户");
        assert_eq!(preview[2].text, "Follow-up user question");
        assert_eq!(preview[3].role, "助手");
        assert_eq!(preview[3].text, "Final assistant reply");

        assert!(provider.session_preview(&sess, 0).is_empty());
        assert!(
            provider
                .session_preview(&make_session("../bad", Some(jsonl)), 4)
                .is_empty()
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_claude_root_purge_conflict_cwd_subagents_incomplete_cwds_and_tilde_config() {
        // 1) Reject `/` in both resolve_project_purge_target and purge_project
        let root = TempDir::new().unwrap();
        let projects = root.path().join("projects");
        let proj_root_cwd = projects.join("-root");
        let proj_conflict = projects.join("-conflict");
        let proj_symlink_alias = projects.join("-alias");
        let proj_subagents = projects.join("-with-subagents");
        fs::create_dir_all(&proj_root_cwd).unwrap();
        fs::create_dir_all(&proj_conflict).unwrap();
        fs::create_dir_all(&proj_symlink_alias).unwrap();
        fs::create_dir_all(proj_subagents.join("subagents")).unwrap();
        fs::create_dir_all(proj_subagents.join("main-sess").join("subagents")).unwrap();

        fs::write(
            proj_root_cwd.join("s1.jsonl"),
            format!("{}\n", json!({"sessionId": "s1", "cwd": "/"})),
        )
        .unwrap();
        assert_eq!(resolve_project_purge_target(&proj_root_cwd), None);

        // Conflicting cwds across files in the same project dir -> None (stays read-only)
        fs::write(
            proj_conflict.join("a.jsonl"),
            format!("{}\n", json!({"sessionId": "ca", "cwd": "/tmp/repo-a"})),
        )
        .unwrap();
        fs::write(
            proj_conflict.join("b.jsonl"),
            format!("{}\n", json!({"sessionId": "cb", "cwd": "/tmp/repo-b"})),
        )
        .unwrap();
        assert_eq!(resolve_project_purge_target(&proj_conflict), None);

        // Same canonical cwd via symlink alias -> resolves consistently
        let real_repo = TempDir::new().unwrap();
        let alias_repo = root.path().join("repo-alias");
        std::os::unix::fs::symlink(real_repo.path(), &alias_repo).unwrap();
        fs::write(
            proj_symlink_alias.join("a.jsonl"),
            format!("{}\n", json!({"sessionId": "sa", "cwd": real_repo.path()})),
        )
        .unwrap();
        fs::write(
            proj_symlink_alias.join("b.jsonl"),
            format!("{}\n", json!({"sessionId": "sb", "cwd": alias_repo})),
        )
        .unwrap();
        assert!(resolve_project_purge_target(&proj_symlink_alias).is_some());

        // 2) `subagents/` running guard in purge_project (both depth 1 and depth 2, ignoring symlinked subagents/)
        let target_repo = TempDir::new().unwrap();
        let target_repo_str = target_repo.path().to_string_lossy().into_owned();
        let other_repo = TempDir::new().unwrap();
        let other_repo_str = other_repo.path().to_string_lossy().into_owned();

        fs::write(
            proj_subagents.join("main.jsonl"),
            format!(
                "{}\n",
                json!({"sessionId": "main-sess", "cwd": target_repo_str})
            ),
        )
        .unwrap();
        fs::write(
            proj_subagents.join("subagents").join("sub1.jsonl"),
            format!("{}\n", json!({"sessionId": "sub-depth1"})),
        )
        .unwrap();
        fs::write(
            proj_subagents
                .join("main-sess")
                .join("subagents")
                .join("sub2.jsonl"),
            format!("{}\n", json!({"sessionId": "sub-depth2"})),
        )
        .unwrap();

        let outside_sub = TempDir::new().unwrap();
        fs::write(
            outside_sub.path().join("evil.jsonl"),
            format!("{}\n", json!({"sessionId": "sub-symlinked"})),
        )
        .unwrap();
        std::os::unix::fs::symlink(outside_sub.path(), proj_subagents.join("sub-link")).unwrap();

        let ids = collect_project_session_ids(&proj_subagents).unwrap();
        assert!(ids.contains("main-sess"));
        assert!(ids.contains("sub-depth1"));
        assert!(ids.contains("sub-depth2"));
        assert!(!ids.contains("sub-symlinked"));

        let bin_dir = TempDir::new().unwrap();
        let mode_file = bin_dir.path().join("mode");
        let env_log = bin_dir.path().join("env.log");
        let purge_log = bin_dir.path().join("purge.log");
        let fake_claude = write_executable_script(
            &bin_dir,
            "fake-claude-sec.sh",
            &format!(
                r#"#!/bin/sh
mode=$(cat "{mode}")
printf '%s|%s\n' "$1" "${{CLAUDE_CONFIG_DIR:-unset}}" >> "{env_log}"
if [ "$1" = "agents" ] && [ "$2" = "--json" ]; then
    if [ "$mode" = "sub2" ]; then
        printf '[{{"sessionId":"sub-depth2","cwd":"{other_repo}"}}]\n'
        exit 0
    fi
    if [ "$mode" = "incomplete_cwd" ]; then
        printf '[{{"cwd":"{target_repo}"}}]\n'
        exit 0
    fi
    if [ "$mode" = "full_other_sid_same_cwd" ]; then
        printf '[{{"sessionId":"other-running-sid","cwd":"{target_repo}"}}]\n'
        exit 0
    fi
    printf '[]\n'
    exit 0
fi
if [ "$1" = "purge" ]; then
    if [ "$2" = "--dry-run" ]; then echo "  dir:    {project}"; exit 0; fi
    echo "$*" >> "{purge_log}"
    exit 0
fi
exit 1
"#,
                mode = mode_file.display(),
                env_log = env_log.display(),
                project = proj_subagents.display(),
                purge_log = purge_log.display(),
                other_repo = other_repo_str,
                target_repo = target_repo_str,
            ),
        );

        let cli_provider = ClaudeProvider::with_test_cli_config(
            root.path().to_path_buf(),
            Some(fake_claude.clone()),
            Duration::from_secs(5),
            true,
        );
        assert!(!cli_provider.purge_project(&proj_subagents, "/", true).ok);
        assert!(!cli_provider.purge_project(&proj_subagents, "/", false).ok);

        fs::write(&mode_file, "sub2").unwrap();
        let sub_blocked = cli_provider.purge_project(&proj_subagents, &target_repo_str, false);
        assert!(
            !sub_blocked.ok,
            "active subagent sessionId must block purge"
        );
        assert!(!purge_log.exists());

        // 3) IncompleteOrFailed probe with active_cwds blocks deleting Unknown session in that cwd,
        //    whereas FullValid matches by active_by_id only so an idle session in that cwd can delete.
        let sess_unk_path = proj_subagents.join("unk-in-repo.jsonl");
        let sess_idle_path = proj_subagents.join("idle-in-repo.jsonl");
        fs::write(&sess_unk_path, b"{}").unwrap();
        fs::write(&sess_idle_path, b"{}").unwrap();

        let mut sess_unk = make_session("unk-in-repo", Some(sess_unk_path.clone()));
        sess_unk.cwd = target_repo_str.clone();
        sess_unk.runtime_state = SessionRuntimeState::Unknown;

        let mut sess_idle = make_session("idle-in-repo", Some(sess_idle_path.clone()));
        sess_idle.cwd = target_repo_str.clone();
        sess_idle.runtime_state = SessionRuntimeState::Idle;

        fs::write(&mode_file, "incomplete_cwd").unwrap();
        let blocked_by_cwd = cli_provider.delete_session(&sess_unk, true);
        assert!(
            !blocked_by_cwd.ok,
            "IncompleteOrFailed active_cwds must block deleting Unknown session in same cwd"
        );
        assert!(sess_unk_path.exists());

        fs::write(&mode_file, "full_other_sid_same_cwd").unwrap();
        let allowed_idle = cli_provider.delete_session(&sess_idle, true);
        assert!(
            allowed_idle.ok,
            "FullValid must match by active_by_id only so idle session in same project can delete: {:?}",
            allowed_idle.detail
        );
        assert!(!sess_idle_path.exists());

        // 4) Symlinked `projects/` directory must be skipped by scan_projects_dir and rejected by validate_delete_target_path.
        let sym_root = TempDir::new().unwrap();
        std::os::unix::fs::symlink(
            root.path().join("projects"),
            sym_root.path().join("projects"),
        )
        .unwrap();
        let sym_provider = ClaudeProvider::with_config(
            sym_root.path().to_path_buf(),
            None,
            Duration::from_secs(5),
        );
        assert!(
            sym_provider
                .discover_sessions(None, &noop_progress)
                .sessions
                .is_empty()
        );
        let sym_del = sym_provider.delete_session(
            &make_session(
                "unk-in-repo",
                Some(
                    sym_root
                        .path()
                        .join("projects")
                        .join("-with-subagents")
                        .join("unk-in-repo.jsonl"),
                ),
            ),
            true,
        );
        assert!(!sym_del.ok);

        // 5) Tilde `CLAUDE_CONFIG_DIR` expands and passes expanded path to subprocesses and resume_env.
        let mut tilde_provider = ClaudeProvider::from_test_env(
            None,
            Some(OsStr::new("~/.claude-tilde-test")),
            Some(fake_claude.clone()),
        );
        tilde_provider.root = root.path().to_path_buf();
        tilde_provider.cli_root_override = Some(root.path().to_path_buf());
        assert_eq!(
            tilde_provider.resume_env(),
            vec![("CLAUDE_CONFIG_DIR".to_string(), root.path().to_path_buf())]
        );
        fs::write(&mode_file, "ok").unwrap();
        let _ = fs::remove_file(&env_log);
        let _ = tilde_provider.probe_claude_agents(Duration::from_secs(2));
        let logged_env = fs::read_to_string(&env_log).unwrap();
        assert!(
            logged_env.contains(&format!("agents|{}", root.path().display())),
            "expanded CLAUDE_CONFIG_DIR must be passed to claude subprocess: {logged_env}"
        );

        // 6) Relative `CLAUDE_CONFIG_DIR` also passes canonical root to subprocesses and resume_env.
        let mut rel_provider = ClaudeProvider::from_test_env(
            None,
            Some(OsStr::new("./rel-claude-dir")),
            Some(fake_claude),
        );
        rel_provider.root = root.path().to_path_buf();
        rel_provider.cli_root_override = Some(root.path().to_path_buf());
        assert!(rel_provider.needs_expanded_claude_config_dir());
        assert_eq!(
            rel_provider.resume_env(),
            vec![("CLAUDE_CONFIG_DIR".to_string(), root.path().to_path_buf())]
        );
        let _ = fs::remove_file(&env_log);
        let _ = rel_provider.probe_claude_agents(Duration::from_secs(2));
        let rel_logged_env = fs::read_to_string(&env_log).unwrap();
        assert!(
            rel_logged_env.contains(&format!("agents|{}", root.path().display())),
            "relative CLAUDE_CONFIG_DIR must pass canonical root to subprocess: {rel_logged_env}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_claude_sanitization_and_truncated_or_incomplete_agents_probe() {
        // 1) extract_agent_running_status sanitizes ANSI & control characters.
        let dirty_obj: Map<String, Value> = serde_json::from_value(json!({
            "sessionId": "s1",
            "status": "busy\x1b[31m\n\x07"
        }))
        .unwrap();
        assert_eq!(extract_agent_running_status(&dirty_obj), "busy");

        let only_ansi_obj: Map<String, Value> = serde_json::from_value(json!({
            "sessionId": "s2",
            "status": "\x1b[31m\t\n"
        }))
        .unwrap();
        assert_eq!(extract_agent_running_status(&only_ansi_obj), "running");

        // 2) run_claude_command preserves sanitized newlines for dry-run, collapses for --yes and errors.
        let dir = TempDir::new().unwrap();
        let mode_file = dir.path().join("cmd_mode.txt");
        let script = write_executable_script(
            &dir,
            "fake-claude-sanitize.sh",
            &format!(
                r#"#!/bin/sh
mode=$(cat "{mode_file}" 2>/dev/null || echo "")
if [ "$1" = "agents" ]; then
    if [ "$mode" = "trunc" ]; then
        printf '[{{"sessionId":"s1","status":"running"}}]'
        head -c 16778240 /dev/zero | tr '\0' ' '
        printf '\n'
        exit 0
    fi
    if [ "$mode" = "incomplete_empty" ]; then
        sh -c 'sleep 3' 2>/dev/null &
        exit 0
    fi
    printf '[]\n'
    exit 0
fi
if [ "$mode" = "dry_ansi" ]; then
    echo "  dir:    {project}"
    printf "\033[31mline one\033[0m\r\t\nline\033]0;osc\007 two\n"
    exit 0
fi
if [ "$mode" = "yes_ansi" ]; then
    printf "\033[31mpurged\033[0m\nline\t2\n"
    exit 0
fi
if [ "$mode" = "err_ansi" ]; then
    printf "\033[31mfatal\nerror\033[0m\tline\n" >&2
    exit 1
fi
exit 0
"#,
                project = dir.path().join("projects/demo").display(),
                mode_file = mode_file.display()
            ),
        );
        let provider = ClaudeProvider::with_test_cli_config(
            dir.path().to_path_buf(),
            Some(script),
            Duration::from_secs(5),
            true,
        );

        let project = dir.path().join("projects").join("demo");
        fs::create_dir_all(&project).unwrap();
        let project = ensure_real_dir(&project).unwrap();
        fs::write(&mode_file, "dry_ansi").unwrap();
        let dry_res =
            provider.run_claude_command(&["purge", "--dry-run", "/tmp/proj"], Some(&project));
        assert!(dry_res.ok);
        assert!(dry_res.detail.ends_with("line one\nline two"));

        fs::write(&mode_file, "yes_ansi").unwrap();
        let yes_res = provider.run_claude_command(&["purge", "--yes", "/tmp/proj"], None);
        assert!(yes_res.ok);
        assert_eq!(yes_res.detail, "purged line 2");

        fs::write(&mode_file, "err_ansi").unwrap();
        let err_dry_res =
            provider.run_claude_command(&["purge", "--dry-run", "/tmp/proj"], Some(&project));
        assert!(!err_dry_res.ok);
        assert_eq!(err_dry_res.detail, "fatal error line");

        // 3) Truncated (>16 MiB) valid JSON array must still return IncompleteOrFailed.
        fs::write(&mode_file, "trunc").unwrap();
        match provider.probe_claude_agents(Duration::from_secs(5)) {
            ClaudeAgentsParse::IncompleteOrFailed {
                active_by_id,
                reason,
                ..
            } => {
                assert!(reason.contains("截断"), "reason={reason}");
                assert!(active_by_id.contains_key("s1"));
            }
            other => panic!("expected IncompleteOrFailed on truncated JSON, got {other:?}"),
        }

        // 4) Incomplete empty stdout (!stdout_complete) must return IncompleteOrFailed.
        fs::write(&mode_file, "incomplete_empty").unwrap();
        match provider.probe_claude_agents(Duration::from_secs(5)) {
            ClaudeAgentsParse::IncompleteOrFailed { reason, .. } => {
                assert!(reason.contains("未完整结束"), "reason={reason}");
            }
            other => {
                panic!("expected IncompleteOrFailed on incomplete empty stdout, got {other:?}")
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn claude_preserves_cwd_identity_and_rechecks_the_selected_directory() {
        use crate::models::annotate_current_dir;
        use crate::tui::TuiApp;
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let a = root.join("repo");
        let b = root.join("repo ");
        let projects = root.join("projects");
        let pa = projects.join("-repo");
        let pb = projects.join("-repo-");
        for (cwd, dir, id) in [(&a, &pa, "a"), (&b, &pb, "b")] {
            fs::create_dir_all(cwd).unwrap();
            fs::create_dir_all(dir).unwrap();
            fs::write(
                dir.join(format!("{id}.jsonl")),
                json!({"sessionId":id,"cwd":cwd}).to_string(),
            )
            .unwrap();
        }
        let fake = write_executable_script(
            &tmp,
            "fake",
            &format!(
                r#"#!/bin/sh
cd "{root}" || exit 2
case "$1:$2" in
    agents:--json) cat active ;;
    purge:--dry-run) printf '  dir:    %s/tasks/b\n  dir:    %s\n' "$PWD" "$(cat plan)" ;;
    purge:--yes) printf '%s' "$3" > confirmed ;;
    *) exit 2 ;;
esac"#,
                root = root.display()
            ),
        );
        let p = ClaudeProvider::with_test_cli_config(
            root.to_owned(),
            Some(fake),
            Duration::from_secs(3),
            true,
        );
        let plan = root.join("plan");
        let confirmed = root.join("confirmed");
        let active = root.join("active");
        fs::write(&active, "[]").unwrap();
        fs::write(&plan, pb.to_str().unwrap()).unwrap();
        let a_rows = p.discover_sessions(Some(&a), &noop_progress).sessions;
        assert_eq!(a_rows.len(), 1);
        assert_eq!(a_rows[0].session_id, "a");
        let mut rows = p.discover_sessions(Some(&b), &noop_progress).sessions;
        assert_eq!(rows.len(), 1);
        annotate_current_dir(&mut rows, Some(&b));
        assert!(rows[0].is_current_dir);
        assert_eq!(rows[0].session_id, "b");
        let cwd = b.to_str().unwrap();
        let entry = p
            .list_data_entries(&projects)
            .unwrap()
            .into_iter()
            .find(|e| e.path == pb)
            .unwrap();
        assert_eq!(entry.purge_target.as_deref(), Some(cwd));
        assert!(p.purge_project(&pb, cwd, true).ok);
        assert!(!p.purge_project(&pb, a.to_str().unwrap(), false).ok);
        for invalid in [
            String::new(),
            pa.display().to_string(),
            format!("{}\n  dir:    {}", pb.display(), pa.display()),
        ] {
            fs::write(&plan, invalid).unwrap();
            assert!(!p.purge_project(&pb, cwd, false).ok);
        }
        assert!(!confirmed.exists());
        fs::write(&plan, pb.to_str().unwrap()).unwrap();

        for item in [
            json!({"kind":"background","state":"done","status":"idle","pid":42,"sessionId":"b","cwd":b}),
            json!({"kind":"background","state":"working","id":"short","cwd":b}),
        ] {
            fs::write(&active, json!([item]).to_string()).unwrap();
            let state = p
                .discover_sessions(Some(&b), &noop_progress)
                .sessions
                .remove(0);
            let expected = if item.get("sessionId").is_some() {
                SessionRuntimeState::Running
            } else {
                SessionRuntimeState::Unknown
            };
            assert_eq!(state.runtime_state, expected);
            assert!(!p.delete_session(&rows[0], true).ok);
            assert!(!p.delete_session(&state, true).ok);
            assert!(!p.purge_project(&pb, cwd, false).ok);
            assert!(!confirmed.exists());
            assert!(pb.join("b.jsonl").exists());
        }
        fs::write(&active, "[]").unwrap();
        assert!(p.purge_project(&pb, cwd, false).ok);
        assert_eq!(fs::read_to_string(confirmed).unwrap(), cwd);
        let app = TuiApp::new(vec![Box::new(p)], rows, false, None, None, String::new());
        assert_eq!(
            app.build_resume_request(&app.sessions[0]).unwrap().cwd,
            Some(b)
        );
    }
}
