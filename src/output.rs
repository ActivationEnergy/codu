use crate::fs_util::{fit_text, human_size, sanitize_single_line, shorten_home};
use crate::models::{
    DeleteMode, ProviderKind, Session, SessionRuntimeState, evaluate_delete_policy,
};
use chrono::Local;
use serde::Serialize;
use std::io::{self, Write};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const TSV_HEADER: &str =
    "SOURCE\tSTATE\tSTATUS\tUPDATED\tSESSION_ID\tSIZE\tNAME / INTRO\tCWD\tDELETABLE";
const TSV_TITLE_MAX_CHARS: usize = 72;

fn truncate_chars(value: &str, limit: usize) -> String {
    if limit == 0 {
        return String::new();
    }
    if value.chars().count() <= limit {
        return value.to_string();
    }
    let mut out: String = value.chars().take(limit - 1).collect();
    out.push('…');
    out
}

/// Write sessions as a tab-separated table with a fixed header row.
pub fn write_tsv<W: Write>(
    out: &mut W,
    sessions: &[Session],
    allow_local_delete: bool,
) -> io::Result<()> {
    writeln!(out, "{TSV_HEADER}")?;
    for session in sessions {
        let updated = session
            .updated
            .with_timezone(&Local)
            .format("%Y-%m-%d %H:%M")
            .to_string();
        let assessment = evaluate_delete_policy(session, allow_local_delete);
        let clean_title =
            truncate_chars(&sanitize_single_line(&session.title), TSV_TITLE_MAX_CHARS);
        writeln!(
            out,
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            sanitize_single_line(session.source.as_str()),
            sanitize_single_line(&session.state),
            sanitize_single_line(session.runtime_state.as_str()),
            sanitize_single_line(&updated),
            sanitize_single_line(&session.session_id),
            sanitize_single_line(&human_size(session.size_bytes)),
            sanitize_single_line(&clean_title),
            sanitize_single_line(&shorten_home(&session.cwd)),
            sanitize_single_line(assessment.mode.as_str()),
        )?;
    }
    Ok(())
}

#[derive(Serialize)]
struct JsonSession<'a> {
    source: ProviderKind,
    updated: String,
    state: &'a str,
    status: &'a str,
    runtime_state: SessionRuntimeState,
    can_resume: bool,
    deletable: bool,
    delete_mode: DeleteMode,
    delete_reason: String,
    is_current_dir: bool,
    session_id: &'a str,
    size_bytes: Option<u64>,
    size_error: Option<&'a str>,
    title: &'a str,
    cwd: &'a str,
    path: Option<String>,
}

/// Write complete session records as formatted JSON with local RFC3339 timestamps.
pub fn write_json<W: Write>(
    out: &mut W,
    sessions: &[Session],
    allow_local_delete: bool,
) -> io::Result<()> {
    let records: Vec<JsonSession<'_>> = sessions
        .iter()
        .map(|session| {
            let assessment = evaluate_delete_policy(session, allow_local_delete);
            JsonSession {
                source: session.source,
                updated: session.updated.with_timezone(&Local).to_rfc3339(),
                state: &session.state,
                status: &session.status,
                runtime_state: session.runtime_state,
                can_resume: session.can_resume,
                deletable: assessment.mode.is_deletable(),
                delete_mode: assessment.mode,
                delete_reason: assessment.reason,
                is_current_dir: session.is_current_dir,
                session_id: &session.session_id,
                size_bytes: session.size_bytes,
                size_error: session.size_error.as_deref(),
                title: &session.title,
                cwd: &session.cwd,
                path: session
                    .path
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned()),
            }
        })
        .collect();

    serde_json::to_writer_pretty(&mut *out, &records).map_err(io::Error::from)?;
    out.write_all(b"\n")
}

struct ProgressState {
    message: String,
    stopped: bool,
}

/// Animated indeterminate progress indicator rendered on stderr during startup discovery.
pub struct StartupProgress {
    enabled: bool,
    shared: Option<Arc<(Mutex<ProgressState>, Condvar)>>,
    thread: Option<JoinHandle<()>>,
}

impl StartupProgress {
    /// Create and optionally start a background stderr spinner until dropped.
    pub fn new(enabled: bool) -> Self {
        if !enabled {
            return Self {
                enabled: false,
                shared: None,
                thread: None,
            };
        }

        let started = Instant::now();
        let initial_message = "正在准备读取会话".to_string();
        Self::draw_frame(0, started, &initial_message);

        let shared = Arc::new((
            Mutex::new(ProgressState {
                message: initial_message,
                stopped: false,
            }),
            Condvar::new(),
        ));
        let worker_shared = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("codu-startup-progress".to_string())
            .spawn(move || {
                let mut frame = 1usize;
                let (lock, cvar) = &*worker_shared;
                let mut guard = match lock.lock() {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
                while !guard.stopped {
                    let wait_res = cvar.wait_timeout(guard, Duration::from_millis(100));
                    guard = match wait_res {
                        Ok((g, _)) => g,
                        Err(poisoned) => poisoned.into_inner().0,
                    };
                    if guard.stopped {
                        break;
                    }
                    let msg = guard.message.clone();
                    drop(guard);
                    Self::draw_frame(frame, started, &msg);
                    frame = frame.wrapping_add(1);
                    guard = match lock.lock() {
                        Ok(g) => g,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                }
            })
            .ok();

        Self {
            enabled: true,
            shared: Some(shared),
            thread,
        }
    }

    /// Update the status message shown beside the progress bar.
    pub fn update(&self, msg: impl Into<String>) {
        if !self.enabled {
            return;
        }
        if let Some(shared) = &self.shared {
            let mut guard = match shared.0.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.message = msg.into();
        }
    }

    fn draw_frame(frame: usize, started: Instant, message: &str) {
        let pos = frame % 20;
        let pos = if pos <= 10 { pos } else { 20 - pos };
        let bar = format!("{}===={}", " ".repeat(pos), " ".repeat(10 - pos));
        let elapsed = started.elapsed().as_secs_f64();
        let line = format!("codu [{bar}] {elapsed:.1}s {message}");
        let width = crossterm::terminal::size()
            .map(|(cols, _)| usize::from(cols))
            .unwrap_or(80);
        let fitted = fit_text(&line, width.saturating_sub(1).max(1));
        let mut stderr = io::stderr().lock();
        let _ = write!(stderr, "\r\x1b[2K{fitted}");
        let _ = stderr.flush();
    }
}

impl Drop for StartupProgress {
    fn drop(&mut self) {
        if !self.enabled {
            return;
        }
        if let Some(shared) = &self.shared {
            let mut guard = match shared.0.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.stopped = true;
            shared.1.notify_all();
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        let mut stderr = io::stderr().lock();
        let _ = write!(stderr, "\r\x1b[2K");
        let _ = stderr.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::SessionRuntimeState;
    use chrono::{DateTime, TimeZone, Utc};
    use std::path::PathBuf;

    fn sample_sessions() -> Vec<Session> {
        let t1 = Utc.timestamp_opt(1_764_953_070, 0).single().unwrap();
        let t2 = Utc.timestamp_opt(1_764_953_130, 0).single().unwrap();
        let t3 = Utc.timestamp_opt(1_764_953_190, 0).single().unwrap();
        let long_title = "a".repeat(80);
        vec![
            Session {
                dsh: None,
                source: ProviderKind::Codex,
                updated: t1,
                state: "active".to_string(),
                status: "idle".to_string(),
                runtime_state: SessionRuntimeState::Idle,
                can_resume: true,
                has_official_delete: true,
                has_local_delete: false,
                is_current_dir: true,
                session_id: "sid-1".to_string(),
                size_bytes: None,
                size_error: Some("目录扫描不完整".to_string()),
                title: long_title,
                cwd: "/tmp/project".to_string(),
                path: None,
            },
            Session {
                dsh: None,
                source: ProviderKind::Agy,
                updated: t2,
                state: "local".to_string(),
                status: "paused".to_string(),
                runtime_state: SessionRuntimeState::Unknown,
                can_resume: true,
                has_official_delete: false,
                has_local_delete: true,
                is_current_dir: false,
                session_id: "sid-2".to_string(),
                size_bytes: Some(0),
                size_error: None,
                title: "中文标题测试".to_string(),
                cwd: "/tmp/other".to_string(),
                path: Some(PathBuf::from("/tmp/brain/sid-2")),
            },
            Session {
                dsh: None,
                source: ProviderKind::Claude,
                updated: t3,
                state: "local".to_string(),
                status: "active:subagent".to_string(),
                runtime_state: SessionRuntimeState::Running,
                can_resume: true,
                has_official_delete: false,
                has_local_delete: true,
                is_current_dir: false,
                session_id: "sid-3".to_string(),
                size_bytes: Some(2048),
                size_error: None,
                title: "运行中任务".to_string(),
                cwd: "/tmp/run".to_string(),
                path: Some(PathBuf::from("/tmp/claude/sid-3.jsonl")),
            },
        ]
    }

    #[test]
    fn test_write_tsv_includes_source_runtime_state_and_deletable_column() {
        let sessions = sample_sessions();
        let mut buf = Vec::new();
        write_tsv(&mut buf, &sessions, false).unwrap();
        let text = String::from_utf8(buf).unwrap();
        let lines: Vec<&str> = text.lines().collect();

        assert_eq!(lines.len(), 4);
        assert_eq!(
            lines[0],
            "SOURCE\tSTATE\tSTATUS\tUPDATED\tSESSION_ID\tSIZE\tNAME / INTRO\tCWD\tDELETABLE"
        );

        let cols1: Vec<&str> = lines[1].split('\t').collect();
        assert_eq!(cols1.len(), 9);
        assert_eq!(cols1[0], "codex");
        assert_eq!(cols1[1], "active");
        assert_eq!(cols1[2], "idle");
        let expected_t1 = sessions[0]
            .updated
            .with_timezone(&Local)
            .format("%Y-%m-%d %H:%M")
            .to_string();
        assert_eq!(cols1[3], expected_t1);
        assert_eq!(cols1[4], "sid-1");
        assert_eq!(cols1[5], "?");
        assert_eq!(cols1[6].chars().count(), 72);
        assert!(cols1[6].ends_with('…'));
        assert_eq!(cols1[7], "/tmp/project");
        assert_eq!(cols1[8], "official");

        let cols2: Vec<&str> = lines[2].split('\t').collect();
        assert_eq!(cols2.len(), 9);
        assert_eq!(cols2[0], "agy");
        assert_eq!(cols2[2], "unknown");
        assert_eq!(cols2[5], "0B");
        assert_eq!(cols2[6], "中文标题测试");
        assert_eq!(cols2[8], "needs_local_flag");

        let cols3: Vec<&str> = lines[3].split('\t').collect();
        assert_eq!(cols3.len(), 9);
        assert_eq!(cols3[0], "claude");
        assert_eq!(cols3[2], "running");
        assert_eq!(cols3[8], "blocked_running");

        let mut buf_allow = Vec::new();
        write_tsv(&mut buf_allow, &sessions, true).unwrap();
        let text_allow = String::from_utf8(buf_allow).unwrap();
        let lines_allow: Vec<&str> = text_allow.lines().collect();
        let cols2_allow: Vec<&str> = lines_allow[2].split('\t').collect();
        let cols3_allow: Vec<&str> = lines_allow[3].split('\t').collect();
        assert_eq!(cols2_allow[8], "local");
        assert_eq!(cols3_allow[8], "blocked_running");
    }

    #[test]
    fn test_write_json_includes_new_fields_and_preserves_legacy_keys() {
        let sessions = sample_sessions();
        let mut buf = Vec::new();
        write_json(&mut buf, &sessions, false).unwrap();
        let raw = String::from_utf8(buf).unwrap();
        assert!(raw.ends_with('\n'));
        assert!(raw.contains("中文标题测试"));

        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let arr = parsed.as_array().expect("JSON root must be an array");
        assert_eq!(arr.len(), 3);

        let first = arr[0].as_object().unwrap();
        assert_eq!(first["source"], "codex");
        assert_eq!(first["state"], "active");
        assert_eq!(first["status"], "idle");
        assert_eq!(first["runtime_state"], "idle");
        assert_eq!(first["can_resume"], true);
        assert_eq!(first["deletable"], true);
        assert_eq!(first["delete_mode"], "official");
        assert!(!first["delete_reason"].as_str().unwrap().is_empty());
        assert_eq!(first["is_current_dir"], true);
        assert_eq!(first["session_id"], "sid-1");
        assert!(first["size_bytes"].is_null());
        assert_eq!(first["size_error"], "目录扫描不完整");
        assert_eq!(first["title"], sessions[0].title);
        assert_eq!(first["cwd"], "/tmp/project");
        assert!(first["path"].is_null());
        let parsed_dt = DateTime::parse_from_rfc3339(first["updated"].as_str().unwrap())
            .expect("updated must be valid RFC3339");
        assert_eq!(parsed_dt.with_timezone(&Utc), sessions[0].updated);

        let second = arr[1].as_object().unwrap();
        assert_eq!(second["source"], "agy");
        assert_eq!(second["status"], "paused");
        assert_eq!(second["runtime_state"], "unknown");
        assert_eq!(second["can_resume"], true);
        assert_eq!(second["deletable"], false);
        assert_eq!(second["delete_mode"], "needs_local_flag");
        assert!(!second["delete_reason"].as_str().unwrap().is_empty());
        assert_eq!(second["is_current_dir"], false);
        assert_eq!(second["size_bytes"], 0);
        assert!(second["size_error"].is_null());
        assert_eq!(second["path"], "/tmp/brain/sid-2");

        let third = arr[2].as_object().unwrap();
        assert_eq!(third["source"], "claude");
        assert_eq!(third["status"], "active:subagent");
        assert_eq!(third["runtime_state"], "running");
        assert_eq!(third["deletable"], false);
        assert_eq!(third["delete_mode"], "blocked_running");

        let mut buf_allow = Vec::new();
        write_json(&mut buf_allow, &sessions, true).unwrap();
        let parsed_allow: serde_json::Value = serde_json::from_slice(&buf_allow).unwrap();
        let arr_allow = parsed_allow.as_array().unwrap();
        assert_eq!(arr_allow[1]["deletable"], true);
        assert_eq!(arr_allow[1]["delete_mode"], "local");
        assert_eq!(arr_allow[2]["deletable"], false);
        assert_eq!(arr_allow[2]["delete_mode"], "blocked_running");
    }

    #[test]
    fn test_write_json_preserves_broken_pipe() {
        struct BrokenPipeWriter;

        impl Write for BrokenPipeWriter {
            fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "broken pipe"))
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let sessions = sample_sessions();
        let err = write_json(&mut BrokenPipeWriter, &sessions, false).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn test_startup_progress_disabled_is_noop() {
        let progress = StartupProgress::new(false);
        progress.update("正在扫描 Codex...");
        progress.update("正在扫描 AGY...");
        drop(progress);
    }

    #[test]
    fn test_write_tsv_sanitizes_control_chars_tabs_newlines_and_ansi_osc() {
        let mut malicious = sample_sessions().remove(0);
        malicious.session_id = "id\tforged\ncol".to_string();
        malicious.state = "active\r\nspoof".to_string();
        malicious.title = "\x1b[31mred\x1b[0m\tcol\nline2\x1b]0;title\x07end".to_string();
        malicious.cwd = "/tmp/dir\twith\ncontrol\x1b[2J".to_string();

        let mut buf = Vec::new();
        write_tsv(&mut buf, &[malicious], false).unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert!(
            !text.contains('\x1b'),
            "ESC leaked into TSV output: {text:?}"
        );
        assert!(
            !text.contains('\x07'),
            "BEL leaked into TSV output: {text:?}"
        );

        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines.len(),
            2,
            "newlines must not forge extra TSV rows: {text:?}"
        );
        let cols: Vec<&str> = lines[1].split('\t').collect();
        assert_eq!(
            cols.len(),
            9,
            "tabs must not forge extra TSV columns: {cols:?}"
        );
        assert_eq!(cols[1], "active  spoof");
        assert_eq!(cols[4], "id forged col");
        assert_eq!(cols[6], "red col line2end");
        assert_eq!(cols[7], "/tmp/dir with control");
    }
}
