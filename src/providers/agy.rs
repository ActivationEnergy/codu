use crate::fs_util::{
    canonical_directory, data_size, ensure_real_dir, for_each_bounded_line, human_size,
    is_absolute_or_tilde, is_safe_session_id, normalize_text, operation_timeout, parse_timestamp,
    read_bounded_preview_lines, sanitize_single_line, strip_ansi_escapes,
};
use crate::models::{
    ActionResult, DataEntry, DiscoveryResult, PreviewMessage, ProviderCapabilities, ProviderKind,
    Session, SessionRuntimeState,
};
use crate::providers::{
    Provider, REPROBE_TTL, collect_preview_messages, default_home_root, probe_timeout,
    reprobe_timeout, resolve_binary, resolve_home_root, run_noninteractive_command,
};
use chrono::{DateTime, Local, LocalResult, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, Metadata};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

const DEFAULT_TITLE: &str = "（无名称或简介）";
const REFUSE_ORPHAN_LOCAL_DELETE: &str =
    "仅剩 brain/ 残留目录；如需本地清理请加 --allow-local-delete";
const TRANSCRIPT_SCAN_MAX_LINE_BYTES: usize = 512 * 1024;

const DATA_DESCRIPTIONS: &[(&str, (&str, &str))] = &[
    (
        "brain",
        (
            "AGY 本地会话产物与日志目录（brain/<id>）。",
            "官方删除会话主文件后残留的 orphan 目录，可在开启 --allow-local-delete 后于会话视图清理。",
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
        ("AGY 运行日志目录。", "建议由 AGY 自行管理；当前只读。"),
    ),
    (
        "conversations",
        (
            "AGY 官方会话记录目录（conversations/*.pb）。",
            "请在会话视图通过 agy 官方接口删除，避免直接删改目录破坏索引。",
        ),
    ),
    (
        "implicit",
        ("AGY 隐式上下文或缓存目录。", "删除影响未确认。"),
    ),
    (
        "knowledge",
        ("AGY 知识库或记忆条目目录。", "删除会失去已保存的知识条目。"),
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

    if parts.len() == 1 && name == "conversations" {
        let (description, impact) = lookup_data_description(name).unwrap_or(("", ""));
        return (
            description.to_string(),
            impact.to_string(),
            "AGY 官方会话记录".to_string(),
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
                "默认只读；若对应 .pb 已删除成为 orphan，开启 --allow-local-delete 后可在会话视图清理。"
                    .to_string(),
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

    if parts.len() >= 2 && name == "conversations" {
        return (
            "AGY 会话主文件或备份记录（conversations/*.pb）。".to_string(),
            "请在会话视图通过 agy 官方接口删除，勿直接手动删除内部文件。".to_string(),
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
    let sanitized = sanitize_single_line(candidate);
    let trimmed = sanitized
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '`'))
        .trim();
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
            &["command working directory:", "working directory:", "cwd:"],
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
    let mut explicit_title: Option<String> = None;
    let mut fallback_title: Option<String> = None;
    let mut latest: Option<DateTime<Utc>> = None;
    let mut cwd: Option<String> = None;

    let _ = for_each_bounded_line(path, TRANSCRIPT_SCAN_MAX_LINE_BYTES, |raw| {
        let Ok(Value::Object(item)) = serde_json::from_slice::<Value>(raw) else {
            return true;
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

        true
    });

    TranscriptInfo {
        title: explicit_title.or(fallback_title),
        updated: latest,
        cwd,
    }
}

fn parse_agy_preview_line(raw: &[u8]) -> Option<PreviewMessage> {
    let Value::Object(item) = serde_json::from_slice::<Value>(raw).ok()? else {
        return None;
    };
    match item.get("type").and_then(Value::as_str)? {
        "USER_INPUT" => {
            if item.get("source").and_then(Value::as_str) == Some("SYSTEM") {
                return None;
            }
            let raw_content = item.get("content").and_then(Value::as_str)?;
            let text = clean_user_content(raw_content);
            if text.is_empty() {
                None
            } else {
                Some(PreviewMessage {
                    role: "用户".to_string(),
                    text,
                })
            }
        }
        "PLANNER_RESPONSE" => {
            let raw_content = item.get("content").and_then(Value::as_str)?;
            let text = normalize_text(raw_content);
            if text.is_empty() {
                None
            } else {
                Some(PreviewMessage {
                    role: "助手".to_string(),
                    text,
                })
            }
        }
        _ => None,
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

fn default_agy_root() -> PathBuf {
    default_home_root(&[".gemini", "antigravity-cli"])
}

fn has_prefix_collision(id: &str, all_stems: &HashSet<String>) -> bool {
    all_stems
        .iter()
        .any(|other| other != id && other.starts_with(id))
}

fn map_agy_status(status: &str) -> SessionRuntimeState {
    match status.trim().to_ascii_lowercase().as_str() {
        "running" | "active" | "busy" | "cancelling" => SessionRuntimeState::Running,
        "idle" | "paused" | "completed" | "stopped" => SessionRuntimeState::Idle,
        _ => SessionRuntimeState::Unknown,
    }
}

fn split_tokens_with_offsets(line: &str) -> Vec<(usize, &str)> {
    let mut tokens = Vec::new();
    let mut start: Option<usize> = None;
    for (idx, ch) in line.char_indices() {
        if ch.is_whitespace() {
            if let Some(s) = start.take() {
                tokens.push((s, &line[s..idx]));
            }
        } else if start.is_none() {
            start = Some(idx);
        }
    }
    if let Some(s) = start {
        tokens.push((s, &line[s..]));
    }
    tokens
}

fn is_yyyy_mm_dd(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit())
        && NaiveDate::parse_from_str(s, "%Y-%m-%d").is_ok()
}

fn is_hh_mm(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() == 5
        && bytes[2] == b':'
        && bytes
            .iter()
            .enumerate()
            .all(|(i, b)| i == 2 || b.is_ascii_digit())
        && NaiveTime::parse_from_str(s, "%H:%M").is_ok()
}

fn parse_local_modified_dst_safe(date_str: &str, time_str: &str) -> Option<DateTime<Utc>> {
    let naive =
        NaiveDateTime::parse_from_str(&format!("{date_str} {time_str}"), "%Y-%m-%d %H:%M").ok()?;
    match Local.from_local_datetime(&naive) {
        LocalResult::Single(dt) | LocalResult::Ambiguous(dt, _) => Some(dt.with_timezone(&Utc)),
        LocalResult::None => Some(naive.and_utc()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AgyListRow {
    session_id: String,
    modified: Option<DateTime<Utc>>,
    status: String,
    runtime_state: SessionRuntimeState,
    title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AgyListParse {
    EmptyValid,
    FullValid(HashMap<String, AgyListRow>),
    IncompleteOrFailed {
        running_ids: HashSet<String>,
        partial_rows: HashMap<String, AgyListRow>,
        unparsed_lines: usize,
        reason: String,
    },
}

fn is_agy_list_header(line: &str) -> bool {
    let cols: Vec<&str> = line.split_whitespace().collect();
    cols.len() == 5
        && cols[0].eq_ignore_ascii_case("ID")
        && cols[1].eq_ignore_ascii_case("SIZE")
        && cols[2].eq_ignore_ascii_case("MODIFIED")
        && cols[3].eq_ignore_ascii_case("STATUS")
        && cols[4].eq_ignore_ascii_case("TITLE")
}

fn parse_agy_list_row(line: &str) -> Option<AgyListRow> {
    let tokens = split_tokens_with_offsets(line);
    if tokens.len() < 5 {
        return None;
    }

    let id = tokens[0].1;
    if !is_safe_session_id(id) {
        return None;
    }

    let anchor = (2..(tokens.len() - 2))
        .find(|&i| is_yyyy_mm_dd(tokens[i].1) && is_hh_mm(tokens[i + 1].1))?;

    let modified = parse_local_modified_dst_safe(tokens[anchor].1, tokens[anchor + 1].1);
    let status = sanitize_single_line(tokens[anchor + 2].1).to_ascii_lowercase();
    if status.is_empty() {
        return None;
    }
    let runtime_state = map_agy_status(&status);
    let title = tokens
        .get(anchor + 3)
        .map(|&(start, _)| normalize_text(&line[start..]))
        .filter(|t| !t.is_empty());

    Some(AgyListRow {
        session_id: id.to_string(),
        modified,
        status,
        runtime_state,
        title,
    })
}

/// AGY 1.5 prints one summary line before the column names.
fn agy_summary_count(line: &str) -> Option<usize> {
    let (count, total) = line
        .strip_prefix("Saved conversations: ")?
        .strip_suffix(')')?
        .split_once(" (total ")?;
    let (size, unit) = total.split_once(' ')?;
    if !matches!(unit, "B" | "KB" | "MB" | "GB" | "TB" | "PB")
        || !size.parse::<f64>().is_ok_and(|n| n.is_finite() && n >= 0.0)
    {
        return None;
    }
    count.parse().ok()
}

fn parse_agy_list_output(raw_stdout: &str) -> AgyListParse {
    let clean = strip_ansi_escapes(raw_stdout);
    let trimmed = clean.trim();
    if trimmed == "No saved conversations found." {
        return AgyListParse::EmptyValid;
    }
    if trimmed.is_empty() {
        return AgyListParse::IncompleteOrFailed {
            running_ids: HashSet::new(),
            partial_rows: HashMap::new(),
            unparsed_lines: 0,
            reason: "agy conversations list 输出为空且缺少哨兵".to_string(),
        };
    }

    let mut saw_header = false;
    let mut expected_count = None;
    let mut unparsed_lines: usize = 0;
    let mut rows: HashMap<String, AgyListRow> = HashMap::new();
    let mut running_ids: HashSet<String> = HashSet::new();

    for raw_line in clean.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        if !saw_header {
            if is_agy_list_header(line) {
                saw_header = true;
            } else if expected_count.is_none()
                && let Some(count) = agy_summary_count(line.trim())
            {
                expected_count = Some(count);
            } else {
                unparsed_lines += 1;
            }
            continue;
        }
        if let Some(row) = parse_agy_list_row(line) {
            if row.runtime_state == SessionRuntimeState::Running {
                running_ids.insert(row.session_id.clone());
            }
            let replace = rows.get(&row.session_id).is_none_or(|existing| {
                row.runtime_state == SessionRuntimeState::Running
                    && existing.runtime_state != SessionRuntimeState::Running
            });
            if replace {
                rows.insert(row.session_id.clone(), row);
            }
        } else {
            unparsed_lines += 1;
        }
    }

    if !saw_header {
        return AgyListParse::IncompleteOrFailed {
            running_ids,
            partial_rows: rows,
            unparsed_lines,
            reason: "agy conversations list 输出缺少预期表头".to_string(),
        };
    }

    if unparsed_lines > 0 {
        return AgyListParse::IncompleteOrFailed {
            running_ids,
            partial_rows: rows,
            unparsed_lines,
            reason: format!("agy conversations list 解析不完整（{unparsed_lines} 行未识别）"),
        };
    }

    if let Some(count) = expected_count
        && count != rows.len()
    {
        return AgyListParse::IncompleteOrFailed {
            reason: format!("agy 会话汇总为 {count} 条，实际识别 {} 条", rows.len()),
            running_ids,
            partial_rows: rows,
            unparsed_lines,
        };
    }
    if rows.is_empty() {
        return AgyListParse::EmptyValid;
    }

    AgyListParse::FullValid(rows)
}

fn probe_agy_conversations(bin: &Path, timeout: Duration) -> AgyListParse {
    let out = match run_noninteractive_command(
        bin,
        &["conversations", "list", "--limit", "0"],
        timeout,
    ) {
        Ok(out) => out,
        Err(err) => {
            return AgyListParse::IncompleteOrFailed {
                running_ids: HashSet::new(),
                partial_rows: HashMap::new(),
                unparsed_lines: 0,
                reason: format!("agy conversations list 调用失败：{err}"),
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
        return AgyListParse::IncompleteOrFailed {
            running_ids: HashSet::new(),
            partial_rows: HashMap::new(),
            unparsed_lines: 0,
            reason: format!("agy conversations list 失败：{detail}"),
        };
    }

    let parsed = parse_agy_list_output(&out.stdout);
    if out.stdout_truncated {
        return match parsed {
            AgyListParse::EmptyValid => AgyListParse::IncompleteOrFailed {
                running_ids: HashSet::new(),
                partial_rows: HashMap::new(),
                unparsed_lines: 0,
                reason: "agy conversations list 输出超过上限被截断".to_string(),
            },
            AgyListParse::FullValid(rows) => {
                let running_ids = rows
                    .iter()
                    .filter(|(_, r)| r.runtime_state == SessionRuntimeState::Running)
                    .map(|(id, _)| id.clone())
                    .collect();
                AgyListParse::IncompleteOrFailed {
                    running_ids,
                    partial_rows: rows,
                    unparsed_lines: 0,
                    reason: "agy conversations list 输出超过上限被截断".to_string(),
                }
            }
            AgyListParse::IncompleteOrFailed {
                running_ids,
                partial_rows,
                unparsed_lines,
                ..
            } => AgyListParse::IncompleteOrFailed {
                running_ids,
                partial_rows,
                unparsed_lines,
                reason: "agy conversations list 输出超过上限被截断".to_string(),
            },
        };
    }
    if !out.stdout_complete {
        return match parsed {
            AgyListParse::IncompleteOrFailed {
                running_ids,
                partial_rows,
                unparsed_lines,
                reason,
            } => AgyListParse::IncompleteOrFailed {
                running_ids,
                partial_rows,
                unparsed_lines,
                reason: format!("{reason}（标准输出未完整结束）"),
            },
            other => other,
        };
    }
    parsed
}

struct ConversationsScan {
    all_stems: HashSet<String>,
    valid_sessions: HashMap<String, (PathBuf, Metadata)>,
    complete: bool,
}

fn scan_conversations_dir(convs_dir: &Path) -> io::Result<ConversationsScan> {
    let real_convs_dir = ensure_real_dir(convs_dir)?;

    let entries = fs::read_dir(&real_convs_dir)?;
    let mut all_stems = HashSet::new();
    let mut valid_sessions = HashMap::new();
    let mut complete = true;

    for entry_res in entries {
        let Ok(entry) = entry_res else {
            complete = false;
            continue;
        };
        let entry_name = entry.file_name();
        if let Some(stem) = entry_name
            .to_str()
            .and_then(|n| n.strip_suffix(".pb"))
            .filter(|s| !s.is_empty())
        {
            all_stems.insert(stem.to_string());
        }
        let real_path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&real_path) else {
            complete = false;
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        let Some(stem) = entry_name
            .to_str()
            .and_then(|n| n.strip_suffix(".pb"))
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if !stem.contains('.') && is_safe_session_id(stem) {
            valid_sessions.insert(stem.to_string(), (convs_dir.join(&entry_name), meta));
        }
    }

    Ok(ConversationsScan {
        all_stems,
        valid_sessions,
        complete,
    })
}

struct BrainEntry {
    dir: PathBuf,
    dir_meta: Metadata,
    transcript_path: Option<PathBuf>,
    info: TranscriptInfo,
}

fn scan_brain_dir(brain_dir: &Path, progress: &dyn Fn(String)) -> HashMap<String, BrainEntry> {
    let Ok(real_brain_dir) = ensure_real_dir(brain_dir) else {
        return HashMap::new();
    };
    let Ok(entries) = fs::read_dir(&real_brain_dir) else {
        return HashMap::new();
    };

    let mut map = HashMap::new();
    let mut checked: usize = 0;

    for entry_res in entries {
        let Ok(entry) = entry_res else {
            continue;
        };
        let real_conv_dir = entry.path();
        let Ok(meta) = fs::symlink_metadata(&real_conv_dir) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let dir_name = entry.file_name().to_string_lossy().into_owned();
        if !is_safe_session_id(&dir_name) {
            continue;
        }

        checked += 1;
        progress(format!("正在扫描 AGY brain/，已检查 {checked} 个会话"));

        let conv_dir = brain_dir.join(entry.file_name());
        let transcript_path = select_transcript_path(&real_conv_dir);
        let info = transcript_path
            .as_deref()
            .map(parse_transcript)
            .unwrap_or_default();

        map.insert(
            dir_name,
            BrainEntry {
                dir: conv_dir,
                dir_meta: meta,
                transcript_path,
                info,
            },
        );
    }

    map
}

enum LiveListSnapshot {
    Healthy {
        fetched_at: Instant,
        rows: HashMap<String, AgyListRow>,
        all_ids: HashSet<String>,
    },
    Failed(String),
}

/// Provider for local Antigravity CLI (`agy`) sessions and `$AGY_HOME` data.
pub struct AgyProvider {
    root: PathBuf,
    bin: Option<PathBuf>,
    timeout: Duration,
    cli_enabled_for_test: bool,
}

impl AgyProvider {
    /// Construct an `AgyProvider` from environment variables (`AGY_HOME`, `AGY_BIN`, `CODU_TIMEOUT`).
    pub fn from_env() -> Self {
        Self {
            root: resolve_home_root("AGY_HOME", &[".gemini", "antigravity-cli"]),
            bin: resolve_binary("AGY_BIN", "agy"),
            timeout: operation_timeout(),
            cli_enabled_for_test: false,
        }
    }

    /// Construct an `AgyProvider` with explicit configuration (primarily for testing).
    ///
    /// Leaves `cli_enabled_for_test` as `false` so non-default roots enforce the root-consistency guard.
    pub fn with_config(root: PathBuf, bin: Option<PathBuf>) -> Self {
        Self {
            root,
            bin,
            timeout: Duration::from_secs(30),
            cli_enabled_for_test: false,
        }
    }

    /// Construct an `AgyProvider` with explicit timeout and test CLI toggle for unit tests.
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
        }
    }

    fn cli_root_consistent(&self) -> bool {
        self.cli_enabled_for_test
            || canonical_directory(&self.root) == canonical_directory(&default_agy_root())
    }

    fn can_use_agy_cli(&self) -> bool {
        self.bin.is_some() && self.cli_root_consistent()
    }

    fn delete_orphan_brain_dir(&self, session: &Session, allow_local_delete: bool) -> ActionResult {
        if !allow_local_delete {
            return ActionResult::err(REFUSE_ORPHAN_LOCAL_DELETE);
        }

        let convs_dir = self.root.join("conversations");
        match fs::symlink_metadata(&convs_dir) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return ActionResult::err(
                        "conversations 目录异常（符号链接或非目录），拒绝按孤儿目录删除",
                    );
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return ActionResult::err(format!(
                    "无法核实 conversations 目录状态，拒绝删除：{err}"
                ));
            }
        }

        let pb_path = convs_dir.join(format!("{}.pb", session.session_id));
        match fs::symlink_metadata(&pb_path) {
            Ok(_) => {
                return ActionResult::err(format!(
                    "检测到 conversations/{}.pb 已重新出现，拒绝按孤儿目录删除",
                    session.session_id
                ));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return ActionResult::err(format!(
                    "无法核实 conversations/{}.pb 状态，拒绝删除：{err}",
                    session.session_id
                ));
            }
        }

        let Some(ref path) = session.path else {
            return ActionResult::err("会话缺少本地目录路径");
        };

        if path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
            || path
                .to_string_lossy()
                .split(['/', '\\'])
                .any(|seg| seg == "." || seg == "..")
        {
            return ActionResult::err("目标路径包含非法相对组件，拒绝删除");
        }

        let Some(file_name) = path.file_name() else {
            return ActionResult::err("目标路径不在 AGY brain/ 目录内，拒绝删除");
        };

        if file_name != OsStr::new(&session.session_id) {
            return ActionResult::err("目标目录名与会话 ID 不一致，拒绝删除");
        }

        let Ok(expected_parent) = ensure_real_dir(&self.root.join("brain")) else {
            return ActionResult::err("无法解析 AGY brain 目录");
        };

        let actual_parent = path.parent().and_then(|p| ensure_real_dir(p).ok());
        if actual_parent.as_ref() != Some(&expected_parent) {
            return ActionResult::err("目标路径不在 AGY brain/ 目录内，拒绝删除");
        }

        let target = expected_parent.join(file_name);
        let meta = match fs::symlink_metadata(&target) {
            Ok(meta) => meta,
            Err(err) => {
                return ActionResult::err(format!("无法读取会话目录：{err}"));
            }
        };

        if meta.file_type().is_symlink() {
            return ActionResult::err("拒绝删除符号链接");
        }
        if !meta.is_dir() {
            return ActionResult::err("目标不是目录，拒绝删除");
        }

        let resolved_parent = target
            .canonicalize()
            .ok()
            .and_then(|c| c.parent().map(Path::to_path_buf));

        if resolved_parent.as_ref() != Some(&expected_parent) {
            return ActionResult::err("目标路径不在 AGY brain/ 目录内，拒绝删除");
        }

        match fs::remove_dir_all(&target) {
            Ok(()) => ActionResult::ok(""),
            Err(err) => ActionResult::err(err.to_string()),
        }
    }

    fn delete_official_pb_session(
        &self,
        session: &Session,
        snapshot: &mut Option<LiveListSnapshot>,
    ) -> ActionResult {
        if !self.cli_root_consistent() {
            return ActionResult::err(
                "当前浏览的 AGY 数据目录与 agy 默认根目录不一致，拒绝调用官方删除",
            );
        }
        let Some(ref bin) = self.bin else {
            return ActionResult::err("找不到 agy 命令，无法执行官方删除");
        };

        // Check `session.path` containment if provided before spawning any subprocess.
        let convs_dir = self.root.join("conversations");
        let pb_path = convs_dir.join(format!("{}.pb", session.session_id));
        if let Some(ref provided_path) = session.path {
            if provided_path
                .components()
                .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
                || provided_path
                    .to_string_lossy()
                    .split(['/', '\\'])
                    .any(|seg| seg == "." || seg == "..")
            {
                return ActionResult::err("目标路径包含非法相对组件，拒绝删除");
            }
            let expected_parent = canonical_directory(&convs_dir);
            let provided_parent = provided_path.parent().map(canonical_directory);
            if provided_path.file_name() != pb_path.file_name()
                || provided_parent.as_ref() != Some(&expected_parent)
            {
                return ActionResult::err("目标路径不在 AGY conversations/ 目录内，拒绝删除");
            }
        }

        // 1. Adaptive live list re-check (fail-closed, TTL = REPROBE_TTL).
        let need_reprobe = match snapshot {
            None => true,
            Some(LiveListSnapshot::Healthy { fetched_at, .. }) => {
                fetched_at.elapsed() >= REPROBE_TTL
            }
            Some(LiveListSnapshot::Failed(_)) => false,
        };
        if need_reprobe {
            match probe_agy_conversations(bin, reprobe_timeout(self.timeout)) {
                AgyListParse::FullValid(rows) => {
                    let all_ids = rows.keys().cloned().collect();
                    *snapshot = Some(LiveListSnapshot::Healthy {
                        fetched_at: Instant::now(),
                        rows,
                        all_ids,
                    });
                }
                AgyListParse::EmptyValid => {
                    *snapshot = Some(LiveListSnapshot::Healthy {
                        fetched_at: Instant::now(),
                        rows: HashMap::new(),
                        all_ids: HashSet::new(),
                    });
                }
                AgyListParse::IncompleteOrFailed { reason, .. } => {
                    *snapshot = Some(LiveListSnapshot::Failed(reason));
                }
            }
        }

        // 2. Verify exact ID presence, non-running state, and zero prefix collisions in live list.
        let (rows, all_ids) = match snapshot {
            Some(LiveListSnapshot::Healthy { rows, all_ids, .. }) => (rows, all_ids),
            Some(LiveListSnapshot::Failed(reason)) => {
                return ActionResult::err(format!("删除前实时状态复核失败，已中止：{reason}"));
            }
            None => unreachable!("snapshot populated above"),
        };

        let Some(live_row) = rows.get(&session.session_id) else {
            return ActionResult::err(format!(
                "实时列表未找到精确会话 ID {}，为防前缀误删已拒绝调用官方删除",
                session.session_id
            ));
        };
        if live_row.runtime_state == SessionRuntimeState::Running {
            return ActionResult::err("会话正在运行，已中止删除");
        }
        if live_row.runtime_state == SessionRuntimeState::Unknown
            && session.runtime_state != SessionRuntimeState::Unknown
        {
            return ActionResult::err("会话状态已变为未知，请刷新后重新确认删除");
        }
        if has_prefix_collision(&session.session_id, all_ids) {
            return ActionResult::err(format!(
                "实时列表中存在以 {} 为前缀的其他会话记录，为防前缀误删已拒绝调用官方删除",
                session.session_id
            ));
        }

        // 3. Immediate pre-delete disk verification for target `.pb` and any prefix-colliding `.pb`.
        let pb_meta = match fs::symlink_metadata(&pb_path) {
            Ok(meta) => meta,
            Err(err) => {
                return ActionResult::err(format!(
                    "未找到 conversations/{}.pb（{err}），拒绝调用官方删除",
                    session.session_id
                ));
            }
        };
        if pb_meta.file_type().is_symlink() || !pb_meta.is_file() {
            return ActionResult::err(format!(
                "conversations/{}.pb 不是普通文件（或为符号链接），拒绝调用官方删除",
                session.session_id
            ));
        }
        let disk_scan = match scan_conversations_dir(&convs_dir) {
            Ok(scan) if scan.complete => scan,
            Ok(_) => {
                return ActionResult::err(
                    "无法完整扫描 conversations/ 目录进行前缀碰撞核验，已拒绝官方删除",
                );
            }
            Err(err) => {
                return ActionResult::err(format!("无法读取 conversations/ 目录：{err}"));
            }
        };
        if has_prefix_collision(&session.session_id, &disk_scan.all_stems) {
            return ActionResult::err(format!(
                "conversations/ 中存在以 {} 为前缀的其他 .pb 文件（如备份文件），已拒绝官方删除",
                session.session_id
            ));
        }

        // 4. Execute `agy conversations clean --yes -- <id>` and verify `.pb` disappears from disk.
        let out = match run_noninteractive_command(
            bin,
            &["conversations", "clean", "--yes", "--", &session.session_id],
            self.timeout,
        ) {
            Ok(out) => out,
            Err(err) => return ActionResult::err(err),
        };
        if !out.success {
            let output = if !out.stderr.trim().is_empty() {
                normalize_text(&out.stderr)
            } else {
                normalize_text(&strip_ansi_escapes(&out.stdout))
            };
            let detail = if output.is_empty() {
                format!(
                    "agy conversations clean 返回状态码 {}",
                    out.exit_code.unwrap_or(-1)
                )
            } else {
                output
            };
            return ActionResult::err(detail);
        }

        match fs::symlink_metadata(&pb_path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Ok(_) => {
                return ActionResult::err(format!(
                    "agy conversations clean 返回成功，但 conversations/{}.pb 仍存在于磁盘",
                    session.session_id
                ));
            }
            Err(err) => {
                return ActionResult::err(format!(
                    "无法确认 conversations/{}.pb 是否已删除：{err}",
                    session.session_id
                ));
            }
        }

        let brain_dir = self.root.join("brain");
        let brain_conv = brain_dir.join(&session.session_id);
        if let Ok(expected_brain_parent) = ensure_real_dir(&brain_dir)
            && let Ok(meta) = fs::symlink_metadata(&brain_conv)
            && !meta.file_type().is_symlink()
            && meta.is_dir()
            && brain_conv
                .parent()
                .and_then(|p| ensure_real_dir(p).ok())
                .as_ref()
                == Some(&expected_brain_parent)
        {
            let (raw_size, complete) = data_size(&brain_conv, &mut HashSet::new());
            let mut orphan = session.clone();
            orphan.state = "orphan".to_string();
            orphan.status = "orphan".to_string();
            orphan.runtime_state = SessionRuntimeState::Orphan;
            orphan.can_resume = false;
            orphan.has_official_delete = false;
            orphan.has_local_delete = true;
            orphan.path = Some(brain_conv);
            if complete {
                orphan.size_bytes = Some(raw_size);
                orphan.size_error = None;
            } else {
                orphan.size_bytes = None;
                orphan.size_error = Some("目录扫描不完整".to_string());
            }
            return ActionResult::ok_updated(
                "已通过官方接口删除主会话文件（保留 brain/ 残留目录）",
                orphan,
            );
        }

        ActionResult::ok("")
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
            can_delete_official: true,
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
        let convs_dir = self.root.join("conversations");
        let brain_dir = self.root.join("brain");

        let (convs_scan, convs_dir_usable, convs_scan_note) =
            match scan_conversations_dir(&convs_dir) {
                Ok(scan) => {
                    let note = if scan.complete {
                        None
                    } else {
                        Some("conversations/ 目录扫描不完整，已禁用官方删除".to_string())
                    };
                    (scan, true, note)
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => (
                    ConversationsScan {
                        all_stems: HashSet::new(),
                        valid_sessions: HashMap::new(),
                        complete: true,
                    },
                    true,
                    None,
                ),
                Err(err) => (
                    ConversationsScan {
                        all_stems: HashSet::new(),
                        valid_sessions: HashMap::new(),
                        complete: false,
                    },
                    false,
                    Some(format!(
                        "无法安全读取 conversations/ 目录（{err}），已禁用官方删除与孤儿判定"
                    )),
                ),
            };

        let mut brain_map = scan_brain_dir(&brain_dir, progress);

        let mut fallback_notes: Vec<String> = Vec::new();
        if let Some(note) = convs_scan_note {
            fallback_notes.push(note);
        }
        let mut cli_healthy = false;
        let mut cli_rows: HashMap<String, AgyListRow> = HashMap::new();
        let mut cli_all_ids: HashSet<String> = HashSet::new();
        let mut running_ids: HashSet<String> = HashSet::new();

        if !convs_scan.valid_sessions.is_empty() {
            if !self.cli_root_consistent() {
                fallback_notes
                    .push("AGY 数据目录与 agy 默认根目录不一致，已禁用官方列表与删除".to_string());
            } else if let Some(ref bin) = self.bin {
                progress("正在通过 agy 查询会话运行状态".to_string());
                match probe_agy_conversations(bin, probe_timeout(self.timeout)) {
                    AgyListParse::EmptyValid => {
                        cli_healthy = true;
                    }
                    AgyListParse::FullValid(rows) => {
                        cli_healthy = true;
                        cli_all_ids = rows.keys().cloned().collect();
                        cli_rows = rows;
                    }
                    AgyListParse::IncompleteOrFailed {
                        running_ids: partial_running,
                        partial_rows,
                        reason,
                        ..
                    } => {
                        cli_healthy = false;
                        running_ids = partial_running;
                        cli_all_ids = partial_rows.keys().cloned().collect();
                        cli_rows = partial_rows;
                        fallback_notes.push(reason);
                    }
                }
            } else {
                fallback_notes.push("未找到 agy 命令，无法探测实时运行状态".to_string());
            }
        }
        let fallback_note = if fallback_notes.is_empty() {
            None
        } else {
            Some(fallback_notes.join("；"))
        };

        let mut sessions = Vec::new();
        let can_resume_normal = self.cli_root_consistent();
        let can_use_cli = self.can_use_agy_cli();

        for (id, (pb_path, pb_meta)) in convs_scan.valid_sessions {
            let brain = brain_map.remove(&id);
            let cwd = sanitize_single_line(
                brain
                    .as_ref()
                    .and_then(|b| b.info.cwd.as_deref())
                    .unwrap_or_default(),
            );

            if let Some(target_dir) = dir_ref
                && (!is_absolute_or_tilde(&cwd)
                    || canonical_directory(Path::new(&cwd)) != target_dir)
            {
                continue;
            }

            let pb_mtime = pb_meta.modified().ok().map(DateTime::<Utc>::from);
            let transcript_updated = brain.as_ref().and_then(|b| b.info.updated);
            let cli_row = cli_rows.get(&id);

            let updated = match (pb_mtime, transcript_updated) {
                (Some(a), Some(b)) => a.max(b),
                (Some(a), None) => a,
                (None, Some(b)) => b,
                (None, None) => cli_row
                    .and_then(|r| r.modified)
                    .or_else(|| {
                        brain.as_ref().and_then(|b| {
                            b.transcript_path
                                .as_deref()
                                .and_then(|p| fs::metadata(p).ok())
                                .and_then(|m| m.modified().ok())
                                .map(DateTime::<Utc>::from)
                        })
                    })
                    .or_else(|| {
                        brain
                            .as_ref()
                            .and_then(|b| b.dir_meta.modified().ok().map(DateTime::<Utc>::from))
                    })
                    .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).unwrap()),
            };

            let (status, runtime_state, listed_by_cli) = if cli_healthy {
                if let Some(row) = cli_row {
                    (row.status.clone(), row.runtime_state, true)
                } else {
                    ("unknown".to_string(), SessionRuntimeState::Unknown, false)
                }
            } else if running_ids.contains(&id) {
                let raw = cli_row
                    .map(|r| r.status.clone())
                    .unwrap_or_else(|| "running".to_string());
                (raw, SessionRuntimeState::Running, false)
            } else {
                ("unknown".to_string(), SessionRuntimeState::Unknown, false)
            };

            let prefix_collision = has_prefix_collision(&id, &convs_scan.all_stems)
                || has_prefix_collision(&id, &cli_all_ids);
            let has_official_delete = convs_scan.complete
                && can_use_cli
                && cli_healthy
                && listed_by_cli
                && !prefix_collision;

            let brain_title = brain.as_ref().and_then(|b| b.info.title.clone());
            let title = cli_row
                .and_then(|r| r.title.clone())
                .or(brain_title)
                .unwrap_or_else(|| DEFAULT_TITLE.to_string());

            let mut seen = HashSet::new();
            let (pb_size, pb_complete) = data_size(&pb_path, &mut seen);
            let (raw_size, complete) = if let Some(ref b) = brain {
                let (brain_size, brain_complete) = data_size(&b.dir, &mut seen);
                (
                    pb_size.saturating_add(brain_size),
                    pb_complete && brain_complete,
                )
            } else {
                (pb_size, pb_complete)
            };
            let (size_bytes, size_error) = if complete {
                (Some(raw_size), None)
            } else {
                (None, Some("目录扫描不完整".to_string()))
            };

            sessions.push(Session {
                dsh: None,
                source: ProviderKind::Agy,
                updated,
                state: "local".to_string(),
                status,
                runtime_state,
                can_resume: can_resume_normal,
                has_official_delete,
                has_local_delete: false,
                is_current_dir: false,
                session_id: id,
                size_bytes,
                size_error,
                title,
                cwd,
                path: Some(pb_path),
            });
        }

        for (id, b) in brain_map {
            if convs_dir_usable {
                let pb_candidate = convs_dir.join(format!("{id}.pb"));
                if !fs::symlink_metadata(&pb_candidate)
                    .is_err_and(|err| err.kind() == io::ErrorKind::NotFound)
                {
                    continue;
                }
            }

            let cwd = sanitize_single_line(b.info.cwd.as_deref().unwrap_or_default());
            if let Some(target_dir) = dir_ref
                && (!is_absolute_or_tilde(&cwd)
                    || canonical_directory(Path::new(&cwd)) != target_dir)
            {
                continue;
            }

            let (raw_size, complete) = data_size(&b.dir, &mut HashSet::new());
            let (size_bytes, size_error) = if complete {
                (Some(raw_size), None)
            } else {
                (None, Some("目录扫描不完整".to_string()))
            };

            let updated = b
                .info
                .updated
                .or_else(|| {
                    b.transcript_path
                        .as_deref()
                        .and_then(|p| fs::metadata(p).ok())
                        .and_then(|m| m.modified().ok())
                        .map(DateTime::<Utc>::from)
                })
                .or_else(|| b.dir_meta.modified().ok().map(DateTime::<Utc>::from))
                .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).unwrap());

            let (state, status, runtime_state, has_local_delete) = if convs_dir_usable {
                (
                    "orphan".to_string(),
                    "orphan".to_string(),
                    SessionRuntimeState::Orphan,
                    true,
                )
            } else {
                (
                    "local".to_string(),
                    "unknown".to_string(),
                    SessionRuntimeState::Unknown,
                    false,
                )
            };

            sessions.push(Session {
                dsh: None,
                source: ProviderKind::Agy,
                updated,
                state,
                status,
                runtime_state,
                can_resume: false,
                has_official_delete: false,
                has_local_delete,
                is_current_dir: false,
                session_id: id,
                size_bytes,
                size_error,
                title: b.info.title.unwrap_or_else(|| DEFAULT_TITLE.to_string()),
                cwd,
                path: Some(b.dir),
            });
        }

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
        let mut snapshot: Option<LiveListSnapshot> = None;
        let mut results = Vec::with_capacity(sessions.len());

        for session in sessions {
            if !is_safe_session_id(&session.session_id) {
                results.push(ActionResult::err("会话 ID 包含非法字符，拒绝删除"));
                continue;
            }
            if session.runtime_state == SessionRuntimeState::Running {
                results.push(ActionResult::err("会话正在运行，默认禁止删除"));
                continue;
            }
            if session.runtime_state == SessionRuntimeState::Orphan || session.state == "orphan" {
                results.push(self.delete_orphan_brain_dir(session, allow_local_delete));
                continue;
            }
            results.push(self.delete_official_pb_session(session, &mut snapshot));
        }

        results
    }

    fn toggle_archive(&self, _session: &Session) -> ActionResult {
        ActionResult::err("AGY 不支持归档或取消归档会话")
    }

    fn resume_command(&self, session: &Session) -> Result<Vec<String>, String> {
        if !is_safe_session_id(&session.session_id) {
            return Err("会话 ID 包含非法字符，拒绝恢复".to_string());
        }
        if session.runtime_state == SessionRuntimeState::Orphan || session.state == "orphan" {
            return Err("AGY 孤儿会话缺少 conversations/*.pb 记录，无法恢复".to_string());
        }
        if !session.can_resume {
            return Err("当前会话不支持恢复".to_string());
        }
        if !self.cli_root_consistent() {
            return Err(
                "当前浏览的 AGY 数据目录与 agy 默认根目录不一致，拒绝调用 agy 恢复会话".to_string(),
            );
        }
        let Some(ref bin) = self.bin else {
            return Err("找不到 agy 命令".to_string());
        };
        Ok(vec![
            bin.to_string_lossy().into_owned(),
            "--conversation".to_string(),
            session.session_id.clone(),
        ])
    }

    fn session_preview(&self, session: &Session, max_messages: usize) -> Vec<PreviewMessage> {
        if max_messages == 0 || !is_safe_session_id(&session.session_id) {
            return Vec::new();
        }
        let Ok(real_brain) = ensure_real_dir(&self.root.join("brain")) else {
            return Vec::new();
        };
        let conv_dir = real_brain.join(&session.session_id);
        let Ok(meta) = fs::symlink_metadata(&conv_dir) else {
            return Vec::new();
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Vec::new();
        }
        let Some(transcript_path) = select_transcript_path(&conv_dir) else {
            return Vec::new();
        };
        let Ok(lines) = read_bounded_preview_lines(&transcript_path) else {
            return Vec::new();
        };
        collect_preview_messages(lines, max_messages, parse_agy_preview_line)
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
                action: if complete {
                    action
                } else {
                    "只读".to_string()
                },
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

        let conversations = by_name
            .get("conversations")
            .map(|e| e.size_bytes)
            .unwrap_or(0);
        let brain = by_name.get("brain").map(|e| e.size_bytes).unwrap_or(0);
        let skills = by_name.get("skills").map(|e| e.size_bytes).unwrap_or(0);
        let plugins = by_name.get("plugins").map(|e| e.size_bytes).unwrap_or(0);
        let logs = by_name.get("logs").map(|e| e.size_bytes).unwrap_or(0);

        vec![
            format!(
                "会话记录 conversations/ {}、产物目录 brain/ {}：按 d 跳转 AGY 会话列表管理。",
                human_size(Some(conversations)),
                human_size(Some(brain))
            ),
            format!(
                "技能 {}、插件 {}、日志 {}：当前在 codu 中只读。",
                human_size(Some(skills)),
                human_size(Some(plugins)),
                human_size(Some(logs))
            ),
            "AGY 会话默认通过官方 agy conversations clean 删除主文件；仅剩 brain/ 的 orphan 残留需加 --allow-local-delete 清理。"
                .to_string(),
        ]
    }

    fn purge_project(
        &self,
        _project_dir: &Path,
        _target_path: &str,
        _dry_run: bool,
    ) -> ActionResult {
        ActionResult::err("AGY 不支持按项目清理")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs::File;
    use std::io::Write;
    use std::time::Duration;
    use tempfile::TempDir;

    fn noop_progress(_msg: String) {}

    fn make_orphan_session(id: &str, path: Option<PathBuf>) -> Session {
        Session {
            dsh: None,
            source: ProviderKind::Agy,
            updated: DateTime::<Utc>::from_timestamp(100, 0).unwrap(),
            state: "orphan".to_string(),
            status: "orphan".to_string(),
            runtime_state: SessionRuntimeState::Orphan,
            can_resume: false,
            has_official_delete: false,
            has_local_delete: true,
            is_current_dir: false,
            session_id: id.to_string(),
            size_bytes: Some(0),
            size_error: None,
            title: "title".to_string(),
            cwd: String::new(),
            path,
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
                "created_at": "2026-12-06T01:03:00Z",
                "content": "z".repeat(600 * 1024)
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
        assert_eq!(s1.state, "orphan");
        assert_eq!(s1.status, "orphan");
        assert_eq!(s1.runtime_state, SessionRuntimeState::Orphan);
        assert!(!s1.can_resume);
        assert!(!s1.has_official_delete);
        assert!(s1.has_local_delete);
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
        assert_eq!(s2.state, "orphan");
        assert_eq!(s2.runtime_state, SessionRuntimeState::Orphan);
        assert_eq!(s2.title, "Fallback full transcript");
        assert_eq!(s2.cwd, "");

        let s3 = by_id.get("conv-uuid-3").unwrap();
        assert_eq!(s3.state, "orphan");
        assert_eq!(s3.runtime_state, SessionRuntimeState::Orphan);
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
        let provider_with_bin = AgyProvider::with_test_cli_config(
            root.path().to_path_buf(),
            Some(PathBuf::from("/usr/local/bin/agy")),
            Duration::from_secs(5),
            true,
        );
        let session = Session {
            dsh: None,
            source: ProviderKind::Agy,
            updated: DateTime::<Utc>::from_timestamp(100, 0).unwrap(),
            state: "local".to_string(),
            status: "idle".to_string(),
            runtime_state: SessionRuntimeState::Idle,
            can_resume: true,
            has_official_delete: true,
            has_local_delete: false,
            is_current_dir: false,
            session_id: "abc-123".to_string(),
            size_bytes: Some(0),
            size_error: None,
            title: "title".to_string(),
            cwd: String::new(),
            path: None,
        };

        let caps = provider_with_bin.capabilities();
        assert!(!caps.can_archive);
        assert!(caps.can_delete_official);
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

        let orphan = make_orphan_session("orphan-123", None);
        assert!(provider_with_bin.resume_command(&orphan).is_err());

        let unsafe_sess = Session {
            session_id: "--flag".to_string(),
            ..session.clone()
        };
        assert!(provider_with_bin.resume_command(&unsafe_sess).is_err());

        let archive_res = provider_with_bin.toggle_archive(&session);
        assert!(!archive_res.ok);

        let purge_res = provider_with_bin.purge_project(Path::new("/tmp"), "/tmp/proj", true);
        assert!(!purge_res.ok);

        let provider_no_bin = AgyProvider::with_test_cli_config(
            root.path().to_path_buf(),
            None,
            Duration::from_secs(5),
            true,
        );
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
        let valid_session = make_orphan_session("valid-uuid", Some(valid_conv.clone()));

        // Default allow_local_delete = false refuses without deleting.
        let denied = provider.delete_session(&valid_session, false);
        assert!(!denied.ok);
        assert_eq!(denied.detail, REFUSE_ORPHAN_LOCAL_DELETE);
        assert!(valid_conv.exists());

        // Path outside brain/ (sibling dir under root) must be refused even with allow_local_delete=true.
        let sibling_dir = root.path().join("skills");
        fs::create_dir_all(&sibling_dir).unwrap();
        let outside_session = make_orphan_session("skills", Some(sibling_dir.clone()));
        let outside_res = provider.delete_session(&outside_session, true);
        assert!(!outside_res.ok);
        assert!(sibling_dir.exists());

        // Path traversal escaping brain/ must be refused.
        let traversal_session =
            make_orphan_session("escape", Some(brain.join("..").join("skills")));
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

            let link_session = make_orphan_session("linked-uuid", Some(symlink_conv.clone()));
            let link_res = provider.delete_session(&link_session, true);
            assert!(!link_res.ok);
            assert!(symlink_conv.symlink_metadata().is_ok());
            assert!(marker.exists());

            // Trailing slash on symlinked dir must still be caught as a symlink.
            let trailing_slash = PathBuf::from(format!("{}/", symlink_conv.display()));
            let trailing_res = provider.delete_session(
                &make_orphan_session("linked-slash", Some(trailing_slash)),
                true,
            );
            assert!(!trailing_res.ok);
            assert!(symlink_conv.symlink_metadata().is_ok());
            assert!(marker.exists());
        }

        // CurDir component inside path must also be refused.
        let dot_path = PathBuf::from(format!("{}/./valid-uuid", brain.display()));
        let dot_res =
            provider.delete_session(&make_orphan_session("dot-uuid", Some(dot_path)), true);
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
        let conversations = root.path().join("conversations");
        let mcp = root.path().join("mcp");
        let skills = root.path().join("skills");
        fs::create_dir_all(brain.join("conv-1")).unwrap();
        fs::create_dir_all(&conversations).unwrap();
        fs::create_dir_all(&mcp).unwrap();
        fs::create_dir_all(&skills).unwrap();
        fs::write(brain.join("conv-1/data.bin"), vec![0u8; 4096]).unwrap();
        fs::write(conversations.join("conv-1.pb"), vec![1u8; 4096]).unwrap();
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
        assert_eq!(by_name["conversations"].action, "会话");
        assert_eq!(by_name["conversations"].source, ProviderKind::Agy);
        assert_eq!(by_name["settings.json"].action, "只读");
        assert_eq!(by_name["mcp"].action, "只读");
        assert_eq!(by_name["skills"].action, "只读");

        let advice = provider.data_advice(&entries);
        assert!(!advice.is_empty());
        assert!(advice.iter().any(|line| line.contains("brain/")));
        assert!(advice.iter().any(|line| line.contains("conversations/")));
    }

    #[test]
    fn test_extract_after_label_handles_non_ascii_without_panic() {
        assert_eq!(
            extract_after_label("İstanbul", &["working directory:"]),
            None
        );
        assert_eq!(extract_after_label("中文前缀内容", &["cwd:"]), None);
        assert_eq!(
            extract_after_label("  CWD:  /tmp/proj  ", &["cwd:"]),
            Some("/tmp/proj")
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_agy_discovers_pb_and_brain_and_distinguishes_orphans() {
        let root = TempDir::new().unwrap();
        let convs = root.path().join("conversations");
        let brain = root.path().join("brain");
        fs::create_dir_all(&convs).unwrap();
        fs::create_dir_all(&brain).unwrap();

        let workspace_a = TempDir::new().unwrap();
        let workspace_b = TempDir::new().unwrap();
        let ws_a_str = workspace_a.path().to_string_lossy().into_owned();
        let ws_b_str = workspace_b.path().to_string_lossy().into_owned();

        // 1. Normal .pb + brain/<id> where transcript_updated > pb_mtime.
        let idle_pb = convs.join("sess-idle.pb");
        fs::write(&idle_pb, vec![0x11u8; 4096]).unwrap();
        let idle_logs = brain
            .join("sess-idle")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&idle_logs).unwrap();
        fs::write(
            idle_logs.join("transcript.jsonl"),
            format!(
                "{}\n",
                json!({
                    "type": "USER_INPUT",
                    "source": "USER_EXPLICIT",
                    "created_at": "2099-01-02T03:04:05Z",
                    "cwd": ws_a_str,
                    "content": "Fallback transcript title"
                })
            ),
        )
        .unwrap();

        // 2. Running .pb + brain/<id> where pb_mtime > transcript_updated.
        let run_pb = convs.join("sess-running.pb");
        fs::write(&run_pb, vec![0x22u8; 4096]).unwrap();
        let run_pb_mtime =
            DateTime::<Utc>::from(fs::metadata(&run_pb).unwrap().modified().unwrap());
        let run_logs = brain
            .join("sess-running")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&run_logs).unwrap();
        fs::write(
            run_logs.join("transcript.jsonl"),
            format!(
                "{}\n",
                json!({
                    "type": "USER_INPUT",
                    "source": "USER_EXPLICIT",
                    "created_at": "2020-01-01T00:00:00Z",
                    "cwd": ws_b_str,
                    "content": "Old transcript"
                })
            ),
        )
        .unwrap();

        // 3. Orphan brain/<id> without .pb.
        let orphan_logs = brain
            .join("orphan-only")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&orphan_logs).unwrap();
        fs::write(
            orphan_logs.join("transcript.jsonl"),
            format!(
                "{}\n",
                json!({
                    "type": "USER_INPUT",
                    "source": "USER_EXPLICIT",
                    "created_at": "2026-12-10T09:00:00Z",
                    "cwd": ws_b_str,
                    "content": "Orphan session prompt"
                })
            ),
        )
        .unwrap();

        let bin_dir = TempDir::new().unwrap();
        let fake_agy = write_executable_script(
            &bin_dir,
            "fake-agy.sh",
            r#"#!/bin/sh
if [ "$1" = "conversations" ] && [ "$2" = "list" ]; then
    printf "\033[1mID            SIZE     MODIFIED          STATUS    TITLE\033[0m\n"
    printf "sess-idle     1.0 MB   2026-12-14 10:00  \033[32midle\033[0m      Official idle title\n"
    printf "sess-running  2.0 MB   2026-12-14 11:00  \033[33mrunning\033[0m   Official running title\n"
    exit 0
fi
exit 1
"#,
        );

        let provider = AgyProvider::with_test_cli_config(
            root.path().to_path_buf(),
            Some(fake_agy.clone()),
            Duration::from_secs(5),
            true,
        );
        let disc = provider.discover_sessions(None, &noop_progress);
        assert!(disc.fallback_note.is_none());
        assert_eq!(disc.sessions.len(), 3);

        let by_id: HashMap<&str, &Session> = disc
            .sessions
            .iter()
            .map(|s| (s.session_id.as_str(), s))
            .collect();

        let expected_idle_size = data_size(&idle_pb, &mut HashSet::new()).0
            + data_size(&brain.join("sess-idle"), &mut HashSet::new()).0;
        let idle = by_id["sess-idle"];
        assert_eq!(idle.runtime_state, SessionRuntimeState::Idle);
        assert_eq!(idle.state, "local");
        assert_eq!(idle.status, "idle");
        assert!(idle.has_official_delete);
        assert!(!idle.has_local_delete);
        assert!(idle.can_resume);
        assert_eq!(idle.size_bytes, Some(expected_idle_size));
        assert_eq!(idle.cwd, ws_a_str);
        assert_eq!(idle.title, "Official idle title");
        assert_eq!(idle.path.as_deref(), Some(idle_pb.as_path()));
        assert_eq!(
            idle.updated,
            DateTime::parse_from_rfc3339("2099-01-02T03:04:05Z")
                .unwrap()
                .with_timezone(&Utc)
        );

        let running = by_id["sess-running"];
        assert_eq!(running.runtime_state, SessionRuntimeState::Running);
        assert_eq!(running.state, "local");
        assert!(running.has_official_delete);
        assert!(!running.has_local_delete);
        assert!(running.can_resume);
        assert_eq!(running.updated, run_pb_mtime);

        let orphan = by_id["orphan-only"];
        assert_eq!(orphan.runtime_state, SessionRuntimeState::Orphan);
        assert_eq!(orphan.state, "orphan");
        assert_eq!(orphan.status, "orphan");
        assert!(!orphan.can_resume);
        assert!(!orphan.has_official_delete);
        assert!(orphan.has_local_delete);
        assert_eq!(
            orphan.path.as_deref(),
            Some(brain.join("orphan-only").as_path())
        );

        // Directory filter runs AFTER merging .pb with brain/<id> cwd.
        let filtered = provider.discover_sessions(Some(workspace_a.path()), &noop_progress);
        assert_eq!(filtered.sessions.len(), 1);
        assert_eq!(filtered.sessions[0].session_id, "sess-idle");

        // Missing brain/ directory does NOT cause early empty return when .pb exists.
        let no_brain_root = TempDir::new().unwrap();
        let no_brain_convs = no_brain_root.path().join("conversations");
        fs::create_dir_all(&no_brain_convs).unwrap();
        fs::write(no_brain_convs.join("sess-idle.pb"), vec![0x33u8; 4096]).unwrap();
        let no_brain_provider = AgyProvider::with_test_cli_config(
            no_brain_root.path().to_path_buf(),
            Some(fake_agy),
            Duration::from_secs(5),
            true,
        );
        let no_brain_disc = no_brain_provider.discover_sessions(None, &noop_progress);
        assert_eq!(no_brain_disc.sessions.len(), 1);
        assert_eq!(no_brain_disc.sessions[0].session_id, "sess-idle");
        assert_eq!(
            no_brain_disc.sessions[0].runtime_state,
            SessionRuntimeState::Idle
        );
    }

    #[test]
    fn agy_native_summary_requires_an_intact_list() {
        let table = "ID                                    SIZE  MODIFIED          STATUS  TITLE\n\
            12345678-1234-4321-8234-123456789012  0 B   2026-12-14 10:01  idle    (untitled)\n";
        let summary = "Saved conversations: 1 (total 0 B)\n\n";
        assert!(matches!(
            parse_agy_list_output(&format!("{summary}{table}")),
            AgyListParse::FullValid(_)
        ));
        for malformed in [
            format!("{summary}{summary}{table}"),
            format!("{summary}{table}bad row\n"),
            format!("Saved conversations: 2 (total 1.13 GB)\n{table}"),
            format!("unexpected\n{table}"),
        ] {
            assert!(matches!(
                parse_agy_list_output(&malformed),
                AgyListParse::IncompleteOrFailed { .. }
            ));
        }
    }

    #[test]
    fn test_agy_list_parser_three_states_and_timestamp_in_title() {
        assert_eq!(
            parse_agy_list_output("\x1b[36mNo saved conversations found.\x1b[0m\n"),
            AgyListParse::EmptyValid
        );
        assert_eq!(
            parse_agy_list_output("ID  SIZE  MODIFIED  STATUS  TITLE\n\n"),
            AgyListParse::EmptyValid
        );
        assert!(matches!(
            parse_agy_list_output(""),
            AgyListParse::IncompleteOrFailed { .. }
        ));

        let valid_out = concat!(
            "\x1b[1mID                                    SIZE     MODIFIED          STATUS    TITLE\x1b[0m\n",
            "id-idle     1.2 MB   2026-12-14 08:30   \x1b[32midle\x1b[0m        fix 2026-12-14 09:00 bug\n",
            "id-paused   512 B    2026-12-14 08:31   paused      paused task\n",
            "id-busy     2.0 MB   2026-12-14 08:32   \x1b[33mbusy\x1b[0m        active task\n",
            "id-weird    10 KB    2026-12-14 08:33   mystery     unknown status\n",
        );
        match parse_agy_list_output(valid_out) {
            AgyListParse::FullValid(rows) => {
                assert_eq!(rows.len(), 4);
                assert_eq!(rows["id-idle"].runtime_state, SessionRuntimeState::Idle);
                assert_eq!(
                    rows["id-idle"].title.as_deref(),
                    Some("fix 2026-12-14 09:00 bug")
                );
                assert_eq!(rows["id-paused"].runtime_state, SessionRuntimeState::Idle);
                assert_eq!(rows["id-busy"].runtime_state, SessionRuntimeState::Running);
                assert_eq!(rows["id-weird"].runtime_state, SessionRuntimeState::Unknown);
            }
            other => panic!("expected FullValid, got {other:?}"),
        }

        let partial_out = concat!(
            "ID  SIZE  MODIFIED  STATUS  TITLE\n",
            "id-run   1.0 MB   2026-12-14 10:00   running   still active\n",
            "id-idle  1.0 MB   2026-12-14 10:01   idle      was idle\n",
            "corrupt-row-without-timestamp\n",
        );
        match parse_agy_list_output(partial_out) {
            AgyListParse::IncompleteOrFailed {
                running_ids,
                unparsed_lines,
                ..
            } => {
                assert_eq!(unparsed_lines, 1);
                assert!(running_ids.contains("id-run"));
                assert!(!running_ids.contains("id-idle"));
            }
            other => panic!("expected IncompleteOrFailed, got {other:?}"),
        }

        // End-to-end check: incomplete CLI parse keeps running warning, degrades idle/unmatched to Unknown (not Orphan), and disables official delete.
        #[cfg(unix)]
        {
            let root = TempDir::new().unwrap();
            let convs = root.path().join("conversations");
            fs::create_dir_all(&convs).unwrap();
            fs::write(convs.join("id-run.pb"), b"pb1").unwrap();
            fs::write(convs.join("id-idle.pb"), b"pb2").unwrap();
            fs::write(convs.join("id-unlisted.pb"), b"pb3").unwrap();

            let bin_dir = TempDir::new().unwrap();
            let fake_agy = write_executable_script(
                &bin_dir,
                "fake-agy-partial.sh",
                r#"#!/bin/sh
printf "ID  SIZE  MODIFIED  STATUS  TITLE\n"
printf "id-run   1.0 MB   2026-12-14 10:00   running   still active\n"
printf "id-idle  1.0 MB   2026-12-14 10:01   idle      was idle\n"
printf "corrupt-row-without-timestamp\n"
"#,
            );
            let provider = AgyProvider::with_test_cli_config(
                root.path().to_path_buf(),
                Some(fake_agy),
                Duration::from_secs(5),
                true,
            );
            let disc = provider.discover_sessions(None, &noop_progress);
            assert!(disc.fallback_note.is_some());
            let by_id: HashMap<&str, &Session> = disc
                .sessions
                .iter()
                .map(|s| (s.session_id.as_str(), s))
                .collect();
            assert_eq!(by_id["id-run"].runtime_state, SessionRuntimeState::Running);
            assert!(!by_id["id-run"].has_official_delete);
            assert_eq!(by_id["id-idle"].runtime_state, SessionRuntimeState::Unknown);
            assert_eq!(by_id["id-idle"].state, "local");
            assert!(!by_id["id-idle"].has_official_delete);
            assert_eq!(
                by_id["id-unlisted"].runtime_state,
                SessionRuntimeState::Unknown
            );
            assert_eq!(by_id["id-unlisted"].state, "local");
            assert!(!by_id["id-unlisted"].has_official_delete);
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_agy_prefix_collision_blocks_official_delete_and_verifies_post_delete_disk() {
        let root = TempDir::new().unwrap();
        let convs = root.path().join("conversations");
        let brain = root.path().join("brain");
        fs::create_dir_all(&convs).unwrap();
        fs::create_dir_all(&brain).unwrap();

        let id_colliding = "uuid-collide";
        let id_clean = "uuid-clean";
        fs::write(convs.join(format!("{id_colliding}.pb")), b"pb-collide").unwrap();
        fs::write(
            convs.join(format!("{id_colliding}.backup.pb")),
            b"pb-backup",
        )
        .unwrap();
        let clean_pb = convs.join(format!("{id_clean}.pb"));
        fs::write(&clean_pb, b"pb-clean").unwrap();

        let clean_brain = brain.join(id_clean);
        fs::create_dir_all(&clean_brain).unwrap();
        fs::write(clean_brain.join("artifact.txt"), vec![0xAAu8; 4096]).unwrap();

        let bin_dir = TempDir::new().unwrap();
        let log_file = bin_dir.path().join("calls.log");
        let fail_rm_flag = bin_dir.path().join("skip-rm");
        let fake_agy = write_executable_script(
            &bin_dir,
            "fake-agy-clean.sh",
            &format!(
                r#"#!/bin/sh
echo "$*" >> "{log}"
if [ "$1" = "conversations" ] && [ "$2" = "list" ]; then
    printf "ID                  SIZE     MODIFIED          STATUS    TITLE\n"
    if [ -f "{convs}/{id_colliding}.pb" ]; then
        printf "{id_colliding}         10 B     2026-12-14 10:00  idle      colliding\n"
    fi
    if [ -f "{convs}/{id_colliding}.backup.pb" ]; then
        printf "{id_colliding}.backup  10 B     2026-12-14 10:00  idle      backup\n"
    fi
    if [ -f "{convs}/{id_clean}.pb" ]; then
        printf "{id_clean}           10 B     2026-12-14 10:00  idle      clean target\n"
    fi
    exit 0
fi
if [ "$1" = "conversations" ] && [ "$2" = "clean" ] && [ "$3" = "--yes" ] && [ "$4" = "--" ]; then
    target="$5"
    if [ -f "{skip_rm}" ]; then
        exit 0
    fi
    rm -f "{convs}/${{target}}.pb"
    exit 0
fi
exit 1
"#,
                log = log_file.display(),
                convs = convs.display(),
                skip_rm = fail_rm_flag.display(),
                id_colliding = id_colliding,
                id_clean = id_clean,
            ),
        );

        let provider = AgyProvider::with_test_cli_config(
            root.path().to_path_buf(),
            Some(fake_agy),
            Duration::from_secs(5),
            true,
        );

        let disc = provider.discover_sessions(None, &noop_progress);
        let by_id: HashMap<&str, &Session> = disc
            .sessions
            .iter()
            .map(|s| (s.session_id.as_str(), s))
            .collect();
        // Backup file must NOT become a normal session, and must disable official delete on uuid-collide.
        assert!(!by_id.contains_key("uuid-collide.backup"));
        assert!(!by_id[id_colliding].has_official_delete);
        assert!(by_id[id_clean].has_official_delete);

        // Attempt delete on colliding ID (both with .pb present and with .pb removed leaving .backup.pb) -> refused without calling clean.
        let res_collide = provider.delete_session(by_id[id_colliding], false);
        assert!(!res_collide.ok);
        assert!(convs.join(format!("{id_colliding}.backup.pb")).exists());

        fs::remove_file(convs.join(format!("{id_colliding}.pb"))).unwrap();
        let res_collide_missing_pb = provider.delete_session(by_id[id_colliding], false);
        assert!(!res_collide_missing_pb.ok);
        assert!(convs.join(format!("{id_colliding}.backup.pb")).exists());
        let calls_so_far = fs::read_to_string(&log_file).unwrap_or_default();
        assert!(!calls_so_far.contains("clean"));

        // Prepare clean target with custom cwd, title, and is_current_dir=true.
        let mut clean_sess = by_id[id_clean].clone();
        clean_sess.cwd = "/tmp/my-project".to_string();
        clean_sess.title = "Keep my title".to_string();
        clean_sess.is_current_dir = true;

        // If `agy clean` exits 0 without removing .pb, delete_session MUST fail and NOT return Orphan.
        fs::write(&fail_rm_flag, b"1").unwrap();
        let failed_post_check = provider.delete_session(&clean_sess, false);
        assert!(!failed_post_check.ok);
        assert!(failed_post_check.updated_session.is_none());
        assert!(clean_pb.exists());
        fs::remove_file(&fail_rm_flag).unwrap();

        // Successful clean removes .pb and transitions to cloned Orphan preserving cwd/title/is_current_dir.
        let ok_res = provider.delete_session(&clean_sess, false);
        assert!(ok_res.ok, "expected clean ok, got: {}", ok_res.detail);
        assert!(!clean_pb.exists());
        let updated = ok_res
            .updated_session
            .expect("remaining brain dir should transition to Orphan");
        assert_eq!(updated.runtime_state, SessionRuntimeState::Orphan);
        assert_eq!(updated.state, "orphan");
        assert_eq!(updated.status, "orphan");
        assert!(!updated.can_resume);
        assert!(!updated.has_official_delete);
        assert!(updated.has_local_delete);
        assert_eq!(updated.cwd, "/tmp/my-project");
        assert_eq!(updated.title, "Keep my title");
        assert!(updated.is_current_dir);
        assert_eq!(updated.path.as_deref(), Some(clean_brain.as_path()));
        let expected_brain_size = data_size(&clean_brain, &mut HashSet::new()).0;
        assert_eq!(updated.size_bytes, Some(expected_brain_size));

        let all_calls = fs::read_to_string(&log_file).unwrap();
        assert!(all_calls.contains(&format!("conversations clean --yes -- {id_clean}")));
    }

    #[cfg(unix)]
    #[test]
    fn test_agy_custom_root_disables_cli_list_clean_and_resume() {
        let root = TempDir::new().unwrap();
        let convs = root.path().join("conversations");
        let brain = root.path().join("brain");
        fs::create_dir_all(&convs).unwrap();
        fs::create_dir_all(brain.join("sess-1")).unwrap();
        let pb_path = convs.join("sess-1.pb");
        fs::write(&pb_path, b"pb-data").unwrap();

        let bin_dir = TempDir::new().unwrap();
        let touched = bin_dir.path().join("cli-was-called");
        let sentinel_bin = write_executable_script(
            &bin_dir,
            "sentinel-agy.sh",
            &format!("#!/bin/sh\ntouch \"{}\"\nexit 0\n", touched.display()),
        );

        // `with_config` defaults cli_enabled = false for non-default root (custom AGY_HOME).
        let provider = AgyProvider::with_config(root.path().to_path_buf(), Some(sentinel_bin));
        let disc = provider.discover_sessions(None, &noop_progress);
        assert_eq!(disc.sessions.len(), 1);
        assert!(disc.fallback_note.is_some());
        let sess = &disc.sessions[0];
        assert_eq!(sess.runtime_state, SessionRuntimeState::Unknown);
        assert!(!sess.can_resume);
        assert!(!sess.has_official_delete);
        assert!(!sess.has_local_delete);

        let del_res = provider.delete_session(sess, true);
        assert!(!del_res.ok);
        let batch_res = provider.delete_sessions(std::slice::from_ref(sess), true);
        assert_eq!(batch_res.len(), 1);
        assert!(!batch_res[0].ok);
        assert!(provider.resume_command(sess).is_err());
        assert!(
            !touched.exists(),
            "agy CLI must never be invoked on mismatched root"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_agy_delete_sessions_reprobe_fail_closed_and_running_block() {
        let root = TempDir::new().unwrap();
        let convs = root.path().join("conversations");
        let brain = root.path().join("brain");
        fs::create_dir_all(&convs).unwrap();
        fs::create_dir_all(&brain).unwrap();

        fs::write(convs.join("s-run.pb"), b"1").unwrap();
        fs::write(convs.join("s-idle.pb"), b"2").unwrap();

        let bin_dir = TempDir::new().unwrap();
        let list_count_file = bin_dir.path().join("list-count");
        let mode_file = bin_dir.path().join("mode");
        let clean_log = bin_dir.path().join("clean-log");

        let fake_agy = write_executable_script(
            &bin_dir,
            "fake-agy-reprobe.sh",
            &format!(
                r#"#!/bin/sh
if [ "$1" = "conversations" ] && [ "$2" = "list" ]; then
    echo x >> "{list_count}"
    mode=$(cat "{mode}")
    if [ "$mode" = "fail" ]; then
        echo "probe failed" >&2
        exit 1
    fi
    if [ "$mode" = "empty" ]; then
        printf "No saved conversations found.\n"
        exit 0
    fi
    if [ "$mode" = "sleep" ]; then
        sleep 2
        exit 0
    fi
    printf "ID      SIZE  MODIFIED          STATUS    TITLE\n"
    if [ "$mode" = "unknown" ]; then
        printf "s-run   10 B  2026-12-14 10:00  mystery   unknown now\n"
    else
        printf "s-run   10 B  2026-12-14 10:00  running   now running\n"
    fi
    printf "s-idle  10 B  2026-12-14 10:00  idle      still idle\n"
    exit 0
fi
if [ "$1" = "conversations" ] && [ "$2" = "clean" ] && [ "$3" = "--yes" ] && [ "$4" = "--" ]; then
    echo "$5" >> "{clean_log}"
    rm -f "{convs}/$5.pb"
    exit 0
fi
exit 1
"#,
                list_count = list_count_file.display(),
                mode = mode_file.display(),
                clean_log = clean_log.display(),
                convs = convs.display(),
            ),
        );

        let make_idle = |id: &str| Session {
            dsh: None,
            source: ProviderKind::Agy,
            updated: DateTime::<Utc>::from_timestamp(100, 0).unwrap(),
            state: "local".to_string(),
            status: "idle".to_string(),
            runtime_state: SessionRuntimeState::Idle,
            can_resume: true,
            has_official_delete: true,
            has_local_delete: false,
            is_current_dir: false,
            session_id: id.to_string(),
            size_bytes: Some(1),
            size_error: None,
            title: id.to_string(),
            cwd: String::new(),
            path: Some(convs.join(format!("{id}.pb"))),
        };

        let s1 = make_idle("s-run");
        let s2 = make_idle("s-idle");

        // 1. Live re-check error aborts batch fail-closed (lists only once, never cleans).
        fs::write(&mode_file, "fail").unwrap();
        let provider = AgyProvider::with_test_cli_config(
            root.path().to_path_buf(),
            Some(fake_agy.clone()),
            Duration::from_secs(5),
            true,
        );
        let fail_results = provider.delete_sessions(&[s1.clone(), s2.clone()], false);
        assert_eq!(fail_results.len(), 2);
        assert!(!fail_results[0].ok);
        assert!(!fail_results[1].ok);
        assert_eq!(
            fs::read_to_string(&list_count_file)
                .unwrap()
                .lines()
                .count(),
            1
        );
        assert!(!clean_log.exists());

        // 2. Live re-check returning EmptyValid also aborts fail-closed without calling clean.
        fs::write(&list_count_file, "").unwrap();
        fs::write(&mode_file, "empty").unwrap();
        let empty_results = provider.delete_sessions(&[s1.clone(), s2.clone()], false);
        assert_eq!(empty_results.len(), 2);
        assert!(!empty_results[0].ok);
        assert!(!empty_results[1].ok);
        assert!(!clean_log.exists());

        // 3. Live re-check timeout aborts batch fail-closed.
        fs::write(&list_count_file, "").unwrap();
        fs::write(&mode_file, "sleep").unwrap();
        let fast_timeout_provider = AgyProvider::with_test_cli_config(
            root.path().to_path_buf(),
            Some(fake_agy),
            Duration::from_millis(120),
            true,
        );
        let timeout_results =
            fast_timeout_provider.delete_sessions(&[s1.clone(), s2.clone()], false);
        assert_eq!(timeout_results.len(), 2);
        assert!(!timeout_results[0].ok);
        assert!(!timeout_results[1].ok);
        assert!(!clean_log.exists());

        fs::write(&mode_file, "unknown").unwrap();
        assert!(provider.delete_session(&s1, false).detail.contains("未知"));
        assert!(!clean_log.exists());

        // The cached snapshot allowed s-run. Once expired the provider must ask again.
        let stale = AgyListRow {
            session_id: s1.session_id.clone(),
            status: "idle".into(),
            runtime_state: SessionRuntimeState::Idle,
            modified: None,
            title: None,
        };
        let mut snapshot = Some(LiveListSnapshot::Healthy {
            fetched_at: Instant::now() - REPROBE_TTL,
            rows: HashMap::from([(s1.session_id.clone(), stale)]),
            all_ids: HashSet::from([s1.session_id.clone()]),
        });
        fs::write(&mode_file, "ok").unwrap();
        let blocked = provider.delete_official_pb_session(&s1, &mut snapshot);
        assert!(!blocked.ok && blocked.detail.contains("运行"));
        assert!(!clean_log.exists());

        // 3. Live re-check returning `running` aborts s-run while s-idle succeeds, caching snapshot within REPROBE_TTL.
        fs::write(&list_count_file, "").unwrap();
        fs::write(&mode_file, "ok").unwrap();
        let ok_results = provider.delete_sessions(&[s1, s2], false);
        assert_eq!(ok_results.len(), 2);
        assert!(!ok_results[0].ok);
        assert!(ok_results[0].detail.contains("运行"));
        assert!(
            ok_results[1].ok,
            "expected s-idle delete ok, got: {}",
            ok_results[1].detail
        );
        assert_eq!(
            fs::read_to_string(&list_count_file)
                .unwrap()
                .lines()
                .count(),
            1
        );
        assert_eq!(fs::read_to_string(&clean_log).unwrap().trim(), "s-idle");
        assert!(convs.join("s-run.pb").exists());
        assert!(!convs.join("s-idle.pb").exists());

        // 4. Orphan delete refuses if conversations/<id>.pb reappeared on disk.
        let orphan_brain = brain.join("orphan-reappeared");
        fs::create_dir_all(&orphan_brain).unwrap();
        fs::write(convs.join("orphan-reappeared.pb"), b"reappeared").unwrap();
        let orphan_sess = make_orphan_session("orphan-reappeared", Some(orphan_brain.clone()));
        let orphan_res = provider.delete_session(&orphan_sess, true);
        assert!(!orphan_res.ok);
        assert!(orphan_brain.exists());
    }

    #[test]
    fn test_agy_session_preview_reads_brain_not_pb_and_is_bounded() {
        let root = TempDir::new().unwrap();
        let convs = root.path().join("conversations");
        let logs = root
            .path()
            .join("brain")
            .join("prev-uuid")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&convs).unwrap();
        fs::create_dir_all(&logs).unwrap();

        let pb_path = convs.join("prev-uuid.pb");
        fs::write(&pb_path, b"\x00\xff\xfeBINARY_PROTOBUF_NOT_JSONL\n").unwrap();

        let transcript = logs.join("transcript.jsonl");
        let mut f = File::create(&transcript).unwrap();
        writeln!(
            f,
            "{}",
            json!({
                "type": "SYSTEM_MESSAGE",
                "source": "SYSTEM",
                "content": "System instructions"
            })
        )
        .unwrap();
        writeln!(
            f,
            "{}",
            json!({
                "type": "USER_INPUT",
                "source": "SYSTEM",
                "content": "Injected background prompt"
            })
        )
        .unwrap();
        writeln!(
            f,
            "{}",
            json!({
                "type": "USER_INPUT",
                "source": "USER_EXPLICIT",
                "content": "<USER_REQUEST>\nFirst explicit question\n</USER_REQUEST>"
            })
        )
        .unwrap();
        // Exceed 512 KiB small-file threshold + >256 KiB single oversized line.
        let huge_payload = "x".repeat(300 * 1024);
        writeln!(
            f,
            "{}",
            json!({
                "type": "PLANNER_RESPONSE",
                "source": "MODEL",
                "content": huge_payload
            })
        )
        .unwrap();
        let padding_line = json!({
            "type": "PLANNER_RESPONSE",
            "source": "MODEL",
            "content": "y".repeat(4000)
        })
        .to_string();
        for _ in 0..80 {
            writeln!(f, "{padding_line}").unwrap();
        }
        writeln!(
            f,
            "{}",
            json!({
                "type": "USER_INPUT",
                "source": "USER_EXPLICIT",
                "content": "<USER_REQUEST>Follow-up question</USER_REQUEST>"
            })
        )
        .unwrap();
        writeln!(
            f,
            "{}",
            json!({
                "type": "PLANNER_RESPONSE",
                "source": "MODEL",
                "content": "Final answer"
            })
        )
        .unwrap();

        let provider = AgyProvider::with_config(root.path().to_path_buf(), None);
        let session = Session {
            dsh: None,
            source: ProviderKind::Agy,
            updated: DateTime::<Utc>::from_timestamp(100, 0).unwrap(),
            state: "local".to_string(),
            status: "idle".to_string(),
            runtime_state: SessionRuntimeState::Idle,
            can_resume: true,
            has_official_delete: true,
            has_local_delete: false,
            is_current_dir: false,
            session_id: "prev-uuid".to_string(),
            size_bytes: Some(100),
            size_error: None,
            title: "Preview test".to_string(),
            cwd: String::new(),
            path: Some(pb_path),
        };

        let preview = provider.session_preview(&session, 4);
        assert_eq!(preview.len(), 4);
        assert_eq!(preview[0].role, "用户");
        assert_eq!(preview[0].text, "First explicit question");
        assert_eq!(preview[2].role, "用户");
        assert_eq!(preview[2].text, "Follow-up question");
        assert_eq!(preview[3].role, "助手");
        assert_eq!(preview[3].text, "Final answer");

        // Unsafe session ID returns empty preview.
        let unsafe_sess = Session {
            session_id: "../escape".to_string(),
            ..session
        };
        assert!(provider.session_preview(&unsafe_sess, 4).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn test_agy_symlink_conversations_non_orphan_and_symlink_pb_prefix_collision() {
        // 1) Symlinked `conversations/` must NOT promote `brain/<id>` to Orphan and must remain non-deletable.
        let root = TempDir::new().unwrap();
        let outside_convs = TempDir::new().unwrap();
        fs::write(outside_convs.path().join("live-1.pb"), b"live").unwrap();
        std::os::unix::fs::symlink(outside_convs.path(), root.path().join("conversations"))
            .unwrap();

        let brain = root.path().join("brain");
        fs::create_dir_all(brain.join("live-1")).unwrap();

        let provider = AgyProvider::with_config(root.path().to_path_buf(), None);
        let disc = provider.discover_sessions(None, &noop_progress);
        assert!(disc.fallback_note.is_some());
        assert_eq!(disc.sessions.len(), 1);
        let s = &disc.sessions[0];
        assert_eq!(s.session_id, "live-1");
        assert_eq!(s.runtime_state, SessionRuntimeState::Unknown);
        assert_ne!(s.state, "orphan");
        assert!(!s.has_official_delete);
        assert!(!s.has_local_delete);
        assert!(!s.can_resume);

        // 2) Symlinked `.backup.pb` entry in `conversations/` still participates in prefix collision!
        let root2 = TempDir::new().unwrap();
        let convs2 = root2.path().join("conversations");
        fs::create_dir_all(&convs2).unwrap();
        let outside_pb = TempDir::new().unwrap();
        let outside_file = outside_pb.path().join("backup.pb");
        fs::write(&outside_file, b"backup").unwrap();
        fs::write(convs2.join("uuid-1.pb"), b"main").unwrap();
        std::os::unix::fs::symlink(&outside_file, convs2.join("uuid-1.backup.pb")).unwrap();

        let bin_dir = TempDir::new().unwrap();
        let clean_called = bin_dir.path().join("clean-called");
        let fake_agy = write_executable_script(
            &bin_dir,
            "fake-agy-symlink-pb.sh",
            &format!(
                r#"#!/bin/sh
if [ "$1" = "conversations" ] && [ "$2" = "list" ]; then
    printf "ID      SIZE  MODIFIED          STATUS  TITLE\n"
    printf "uuid-1  10 B  2026-12-14 10:00  idle    target\n"
    exit 0
fi
if [ "$1" = "conversations" ] && [ "$2" = "clean" ]; then
    touch "{clean_called}"
    exit 0
fi
exit 1
"#,
                clean_called = clean_called.display()
            ),
        );
        let provider2 = AgyProvider::with_test_cli_config(
            root2.path().to_path_buf(),
            Some(fake_agy),
            Duration::from_secs(5),
            true,
        );
        let disc2 = provider2.discover_sessions(None, &noop_progress);
        assert_eq!(disc2.sessions.len(), 1);
        assert_eq!(disc2.sessions[0].session_id, "uuid-1");
        assert!(
            !disc2.sessions[0].has_official_delete,
            "symlinked .pb prefix collision must block official delete"
        );
        let del_res = provider2.delete_session(&disc2.sessions[0], false);
        assert!(!del_res.ok);
        assert!(!clean_called.exists());

        // 3) Symlinked `brain/` directory must be refused by delete_orphan_brain_dir.
        let root3 = TempDir::new().unwrap();
        let outside_brain = TempDir::new().unwrap();
        let victim = outside_brain.path().join("orphan-victim");
        fs::create_dir_all(&victim).unwrap();
        fs::write(victim.join("keep.txt"), b"important").unwrap();
        std::os::unix::fs::symlink(outside_brain.path(), root3.path().join("brain")).unwrap();
        let provider3 = AgyProvider::with_config(root3.path().to_path_buf(), None);
        let orphan_sess = make_orphan_session(
            "orphan-victim",
            Some(root3.path().join("brain").join("orphan-victim")),
        );
        let brain_del = provider3.delete_session(&orphan_sess, true);
        assert!(!brain_del.ok);
        assert!(victim.join("keep.txt").exists());

        // 4) Symlinked or non-directory `conversations/` must be refused by delete_orphan_brain_dir.
        let root4 = TempDir::new().unwrap();
        let empty_outside_convs = TempDir::new().unwrap();
        std::os::unix::fs::symlink(
            empty_outside_convs.path(),
            root4.path().join("conversations"),
        )
        .unwrap();
        let brain4_target = root4.path().join("brain").join("orphan-conv-sym");
        fs::create_dir_all(&brain4_target).unwrap();
        let provider4 = AgyProvider::with_config(root4.path().to_path_buf(), None);
        let orphan4 = make_orphan_session("orphan-conv-sym", Some(brain4_target.clone()));
        let conv_sym_del = provider4.delete_session(&orphan4, true);
        assert!(
            !conv_sym_del.ok,
            "symlinked conversations/ must refuse orphan delete"
        );
        assert!(brain4_target.exists());

        let root5 = TempDir::new().unwrap();
        fs::write(root5.path().join("conversations"), b"not-a-dir").unwrap();
        let brain5_target = root5.path().join("brain").join("orphan-conv-file");
        fs::create_dir_all(&brain5_target).unwrap();
        let provider5 = AgyProvider::with_config(root5.path().to_path_buf(), None);
        let orphan5 = make_orphan_session("orphan-conv-file", Some(brain5_target.clone()));
        let conv_file_del = provider5.delete_session(&orphan5, true);
        assert!(
            !conv_file_del.ok,
            "non-dir conversations must refuse orphan delete"
        );
        assert!(brain5_target.exists());
    }

    #[cfg(unix)]
    #[test]
    fn test_agy_status_sanitization_and_truncated_or_incomplete_probe_fail_closed() {
        // 1) Status strings with ANSI/control chars are sanitized via sanitize_single_line.
        let dirty_row = parse_agy_list_row(
            "sess-1  10 B  2026-12-14 10:00  running\x1b[31m\x07\x08  clean title",
        )
        .unwrap();
        assert_eq!(dirty_row.status, "running");
        assert_eq!(dirty_row.runtime_state, SessionRuntimeState::Running);

        let only_ctrl_row =
            parse_agy_list_row("sess-2  10 B  2026-12-14 10:00  \x07\x08  clean title");
        assert!(only_ctrl_row.is_none());

        // 2) Truncated (>16 MiB) valid-looking output must still return IncompleteOrFailed.
        let bin_dir = TempDir::new().unwrap();
        let trunc_agy = write_executable_script(
            &bin_dir,
            "fake-agy-trunc.sh",
            r#"#!/bin/sh
printf "ID      SIZE  MODIFIED          STATUS   TITLE\n"
printf "sess-run 10 B 2026-12-14 10:00  running  active\n"
head -c 16778240 /dev/zero | tr '\0' ' '
printf "\n"
"#,
        );
        match probe_agy_conversations(&trunc_agy, Duration::from_secs(5)) {
            AgyListParse::IncompleteOrFailed {
                running_ids,
                reason,
                ..
            } => {
                assert!(reason.contains("截断"), "reason={reason}");
                assert!(running_ids.contains("sess-run"));
            }
            other => panic!("expected IncompleteOrFailed on truncated output, got {other:?}"),
        }

        // 3) Grandchild holding stdout open with empty output fails closed (!stdout_complete).
        let hang_empty_agy = write_executable_script(
            &bin_dir,
            "fake-agy-incomplete-empty.sh",
            "#!/bin/sh\nsh -c 'sleep 3' 2>/dev/null &\nexit 0\n",
        );
        match probe_agy_conversations(&hang_empty_agy, Duration::from_secs(5)) {
            AgyListParse::IncompleteOrFailed { reason, .. } => {
                assert!(reason.contains("未完整结束"), "reason={reason}");
            }
            other => {
                panic!("expected IncompleteOrFailed on incomplete empty output, got {other:?}")
            }
        }
    }
}
