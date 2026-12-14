use crate::fs_util::{fit_text, human_size, shorten_home};
use crate::models::{ProviderKind, Session};
use chrono::Local;
use serde::Serialize;
use std::io::{self, Write};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const TSV_HEADER: &str = "SOURCE\tSTATE\tSTATUS\tUPDATED\tSESSION_ID\tSIZE\tNAME / INTRO\tCWD";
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
pub fn write_tsv<W: Write>(out: &mut W, sessions: &[Session]) -> io::Result<()> {
    writeln!(out, "{TSV_HEADER}")?;
    for session in sessions {
        let updated = session.updated.with_timezone(&Local).format("%Y-%m-%d %H:%M");
        writeln!(
            out,
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            session.source.as_str(),
            session.state,
            session.status,
            updated,
            session.session_id,
            human_size(session.size_bytes),
            truncate_chars(&session.title, TSV_TITLE_MAX_CHARS),
            shorten_home(&session.cwd),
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
    session_id: &'a str,
    size_bytes: Option<u64>,
    size_error: Option<&'a str>,
    title: &'a str,
    cwd: &'a str,
    path: Option<String>,
}

/// Write complete session records as formatted JSON with local RFC3339 timestamps.
pub fn write_json<W: Write>(out: &mut W, sessions: &[Session]) -> io::Result<()> {
    let records: Vec<JsonSession<'_>> = sessions
        .iter()
        .map(|session| JsonSession {
            source: session.source,
            updated: session.updated.with_timezone(&Local).to_rfc3339(),
            state: &session.state,
            status: &session.status,
            session_id: &session.session_id,
            size_bytes: session.size_bytes,
            size_error: session.size_error.as_deref(),
            title: &session.title,
            cwd: &session.cwd,
            path: session
                .path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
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
        let long_title = "a".repeat(80);
        vec![
            Session {
                source: ProviderKind::Codex,
                updated: t1,
                state: "active".to_string(),
                status: "idle".to_string(),
                runtime_state: SessionRuntimeState::Idle,
                can_resume: true,
                has_official_delete: true,
                has_local_delete: false,
                is_current_dir: false,
                session_id: "sid-1".to_string(),
                size_bytes: None,
                size_error: Some("目录扫描不完整".to_string()),
                title: long_title,
                cwd: "/tmp/project".to_string(),
                path: None,
            },
            Session {
                source: ProviderKind::Agy,
                updated: t2,
                state: "local".to_string(),
                status: "unknown".to_string(),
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
        ]
    }

    #[test]
    fn test_write_tsv_includes_source_and_unknown_size() {
        let sessions = sample_sessions();
        let mut buf = Vec::new();
        write_tsv(&mut buf, &sessions).unwrap();
        let text = String::from_utf8(buf).unwrap();
        let lines: Vec<&str> = text.lines().collect();

        assert_eq!(lines.len(), 3);
        assert_eq!(
            lines[0],
            "SOURCE\tSTATE\tSTATUS\tUPDATED\tSESSION_ID\tSIZE\tNAME / INTRO\tCWD"
        );

        let cols1: Vec<&str> = lines[1].split('\t').collect();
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

        let cols2: Vec<&str> = lines[2].split('\t').collect();
        assert_eq!(cols2[0], "agy");
        assert_eq!(cols2[5], "0B");
        assert_eq!(cols2[6], "中文标题测试");
    }

    #[test]
    fn test_write_json_includes_source_and_preserves_legacy_keys() {
        let sessions = sample_sessions();
        let mut buf = Vec::new();
        write_json(&mut buf, &sessions).unwrap();
        let raw = String::from_utf8(buf).unwrap();
        assert!(raw.ends_with('\n'));
        assert!(raw.contains("中文标题测试"));

        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let arr = parsed.as_array().expect("JSON root must be an array");
        assert_eq!(arr.len(), 2);

        let first = arr[0].as_object().unwrap();
        assert_eq!(first["source"], "codex");
        assert_eq!(first["state"], "active");
        assert_eq!(first["status"], "idle");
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
        assert_eq!(second["size_bytes"], 0);
        assert!(second["size_error"].is_null());
        assert_eq!(second["path"], "/tmp/brain/sid-2");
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
        let err = write_json(&mut BrokenPipeWriter, &sessions).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn test_startup_progress_disabled_is_noop() {
        let progress = StartupProgress::new(false);
        progress.update("正在扫描 Codex...");
        progress.update("正在扫描 AGY...");
        drop(progress);
    }
}
