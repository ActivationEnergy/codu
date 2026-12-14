pub mod agy;
pub mod claude;
pub mod codex;

pub use agy::AgyProvider;
pub use claude::ClaudeProvider;
pub use codex::CodexProvider;

use crate::fs_util::{BoundedPreviewLines, canonical_directory, find_in_path, home_dir};
use crate::models::{
    ActionResult, DataEntry, DiscoveryResult, PreviewMessage, ProviderCapabilities, ProviderKind,
    Session,
};
use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

pub(crate) const REPROBE_TTL: Duration = Duration::from_secs(2);
const PIPE_DRAIN_GRACE: Duration = Duration::from_millis(200);

/// Unified interface implemented by each local session provider (`codex`, `agy`, `claude`).
pub trait Provider: Send + Sync {
    /// Stable provider identifier.
    fn kind(&self) -> ProviderKind;

    /// Human-readable display name.
    fn label(&self) -> &'static str;

    /// Action capabilities supported by this provider.
    fn capabilities(&self) -> ProviderCapabilities;

    /// Root data directory (e.g. `$CODEX_HOME`, `$AGY_HOME`, `$CLAUDE_HOME`).
    fn root_dir(&self) -> PathBuf;

    /// Discover local sessions, optionally filtered to an exact canonical working directory.
    fn discover_sessions(
        &self,
        directory: Option<&Path>,
        progress: &dyn Fn(String),
    ) -> DiscoveryResult;

    /// Delete one session according to provider capabilities and `--allow-local-delete`.
    fn delete_session(&self, session: &Session, allow_local_delete: bool) -> ActionResult;

    /// Batch delete entry point; providers may override to perform adaptive live re-checking.
    fn delete_sessions(&self, sessions: &[Session], allow_local_delete: bool) -> Vec<ActionResult> {
        sessions
            .iter()
            .map(|s| self.delete_session(s, allow_local_delete))
            .collect()
    }

    /// Archive or unarchive one session when supported by the provider.
    fn toggle_archive(&self, session: &Session) -> ActionResult;

    /// Build the argument vector (`[program, arg1, ...]`) to resume a session.
    fn resume_command(&self, session: &Session) -> Result<Vec<String>, String>;

    /// Extra environment variables required when resuming a session via this provider's CLI.
    fn resume_env(&self) -> Vec<(String, PathBuf)> {
        Vec::new()
    }

    /// Extract bounded recent conversation turns for the session detail overlay.
    fn session_preview(&self, _session: &Session, _max_messages: usize) -> Vec<PreviewMessage> {
        Vec::new()
    }

    /// List entries inside a directory under this provider's data root.
    fn list_data_entries(&self, directory: &Path) -> std::io::Result<Vec<DataEntry>>;

    /// Generate provider-specific disk usage advice for the current directory entries.
    fn data_advice(&self, entries: &[DataEntry]) -> Vec<String>;

    /// Execute or preview (`dry_run`) project-level cleanup when supported.
    fn purge_project(&self, target_path: &str, dry_run: bool) -> ActionResult;
}

/// Cap initial status probe subprocess calls at 5 seconds.
pub(crate) fn probe_timeout(timeout: Duration) -> Duration {
    timeout.min(Duration::from_secs(5))
}

/// Cap pre-delete live re-check subprocess calls at 3 seconds.
pub(crate) fn reprobe_timeout(timeout: Duration) -> Duration {
    timeout.min(Duration::from_secs(3))
}

pub(crate) fn format_secs(dur: Duration) -> String {
    let secs = dur.as_secs_f64();
    if (secs - secs.round()).abs() < 1e-6 {
        format!("{}", secs.round() as u64)
    } else {
        format!("{secs:.2}")
    }
}

/// Captured output from a non-interactive external CLI invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommandOutput {
    pub success: bool,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// Spawn a non-interactive CLI subprocess with null stdin, disabled ANSI colors,
/// separate stdout/stderr drainer threads, and a hard wall-clock timeout.
pub(crate) fn run_noninteractive_command(
    bin: &Path,
    args: &[&str],
    timeout: Duration,
) -> Result<CommandOutput, String> {
    run_noninteractive_command_with_env(bin, args, &[], timeout)
}

/// Spawn a non-interactive CLI subprocess with optional environment variable overrides.
pub(crate) fn run_noninteractive_command_with_env(
    bin: &Path,
    args: &[&str],
    env_overrides: &[(&str, &OsStr)],
    timeout: Duration,
) -> Result<CommandOutput, String> {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("NO_COLOR", "1")
        .env_remove("FORCE_COLOR")
        .env_remove("CLICOLOR_FORCE");
    for (key, val) in env_overrides {
        cmd.env(key, val);
    }
    let mut child = cmd.spawn().map_err(|err| err.to_string())?;

    let stdout_rx = child.stdout.take().map(|mut pipe| {
        let (tx, rx) = mpsc::sync_channel::<String>(1);
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            let _ = tx.send(String::from_utf8_lossy(&buf).into_owned());
        });
        rx
    });
    let stderr_rx = child.stderr.take().map(|mut pipe| {
        let (tx, rx) = mpsc::sync_channel::<String>(1);
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            let _ = tx.send(String::from_utf8_lossy(&buf).into_owned());
        });
        rx
    });

    let deadline = Instant::now() + timeout;
    let mut wait_err: Option<String> = None;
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
                wait_err = Some(err.to_string());
                break None;
            }
        }
    };

    let drain_deadline = Instant::now() + PIPE_DRAIN_GRACE;
    let stdout = stdout_rx
        .and_then(|rx| {
            let rem = drain_deadline.saturating_duration_since(Instant::now());
            rx.recv_timeout(rem).ok()
        })
        .unwrap_or_default();
    let stderr = stderr_rx
        .and_then(|rx| {
            let rem = drain_deadline.saturating_duration_since(Instant::now());
            rx.recv_timeout(rem).ok()
        })
        .unwrap_or_default();

    if let Some(err) = wait_err {
        return Err(err);
    }

    let Some(exit_status) = status else {
        return Err(format!("命令在 {} 秒后超时", format_secs(timeout)));
    };

    Ok(CommandOutput {
        success: exit_status.success(),
        exit_code: exit_status.code(),
        stdout,
        stderr,
    })
}

/// Assemble up to `max_messages` preview turns from bounded head/tail file lines,
/// keeping the first user prompt and recent turns deduplicated by absolute byte offset.
pub(crate) fn collect_preview_messages<F>(
    lines: BoundedPreviewLines,
    max_messages: usize,
    mut parse: F,
) -> Vec<PreviewMessage>
where
    F: FnMut(&[u8]) -> Option<PreviewMessage>,
{
    if max_messages == 0 {
        return Vec::new();
    }

    let head_msgs: Vec<(u64, PreviewMessage)> = lines
        .head
        .iter()
        .filter_map(|(offset, raw)| parse(raw).map(|msg| (*offset, msg)))
        .collect();
    let tail_msgs: Vec<(u64, PreviewMessage)> = lines
        .tail
        .iter()
        .filter_map(|(offset, raw)| parse(raw).map(|msg| (*offset, msg)))
        .collect();

    let first_user = head_msgs
        .iter()
        .find(|(_, msg)| msg.role == "用户")
        .cloned();
    let first_offset = first_user.as_ref().map(|(offset, _)| *offset);
    let recent_limit = if first_user.is_some() {
        max_messages.saturating_sub(1)
    } else {
        max_messages
    };

    let recent_pool = if tail_msgs.is_empty() {
        &head_msgs
    } else {
        &tail_msgs
    };

    let mut filtered_recent: Vec<(u64, PreviewMessage)> = recent_pool
        .iter()
        .filter(|(offset, _)| first_offset.is_none_or(|fo| *offset > fo))
        .cloned()
        .collect();
    let start = filtered_recent.len().saturating_sub(recent_limit);
    let recent_tail = filtered_recent.drain(start..).map(|(_, msg)| msg);

    let mut out = Vec::with_capacity(max_messages);
    if let Some((_, msg)) = first_user {
        out.push(msg);
    }
    out.extend(recent_tail);
    out
}

/// Deduplicate CLI `--source` flags while preserving order, defaulting to all providers when empty.
pub fn deduplicate_sources(sources: &[ProviderKind]) -> Vec<ProviderKind> {
    if sources.is_empty() {
        return vec![
            ProviderKind::Codex,
            ProviderKind::Agy,
            ProviderKind::Claude,
        ];
    }

    let mut out = Vec::with_capacity(sources.len());
    for &source in sources {
        if !out.contains(&source) {
            out.push(source);
        }
    }
    out
}

/// Resolve default relative components under `$HOME`.
pub(crate) fn default_home_root(default_parts: &[&str]) -> PathBuf {
    let mut root = home_dir().unwrap_or_default();
    for part in default_parts {
        root.push(part);
    }
    root
}

/// Resolve a provider root directory from `env_var` or default relative components under `$HOME`.
pub(crate) fn resolve_home_root(env_var: &str, default_parts: &[&str]) -> PathBuf {
    resolve_home_root_from(std::env::var_os(env_var).as_deref(), default_parts)
}

pub(crate) fn resolve_home_root_from(val: Option<&OsStr>, default_parts: &[&str]) -> PathBuf {
    if let Some(val) = val.filter(|v| !v.is_empty()) {
        return canonical_directory(Path::new(val));
    }
    default_home_root(default_parts)
}

/// Resolve a provider CLI binary from `env_var` or by searching `PATH`.
pub(crate) fn resolve_binary(env_var: &str, binary_name: &str) -> Option<PathBuf> {
    std::env::var_os(env_var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| find_in_path(binary_name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Duration;
    use tempfile::TempDir;

    #[test]
    fn test_deduplicate_sources_defaults_and_preserves_order() {
        assert_eq!(
            deduplicate_sources(&[]),
            vec![ProviderKind::Codex, ProviderKind::Agy, ProviderKind::Claude]
        );
        assert_eq!(
            deduplicate_sources(&[
                ProviderKind::Agy,
                ProviderKind::Codex,
                ProviderKind::Agy,
                ProviderKind::Claude,
                ProviderKind::Codex,
            ]),
            vec![ProviderKind::Agy, ProviderKind::Codex, ProviderKind::Claude]
        );
    }

    #[test]
    fn test_timeout_helpers_and_reprobe_ttl() {
        assert_eq!(REPROBE_TTL, Duration::from_secs(2));
        assert_eq!(probe_timeout(Duration::from_secs(30)), Duration::from_secs(5));
        assert_eq!(probe_timeout(Duration::from_secs(2)), Duration::from_secs(2));
        assert_eq!(reprobe_timeout(Duration::from_secs(30)), Duration::from_secs(3));
        assert_eq!(reprobe_timeout(Duration::from_secs(1)), Duration::from_secs(1));
    }

    #[cfg(unix)]
    #[test]
    fn test_run_noninteractive_command_env_separation_and_timeout() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let script = dir.path().join("cmd.sh");
        fs::write(
            &script,
            r#"#!/bin/sh
if [ "$1" = "sleep" ]; then
    exec sleep 5
fi
printf "NO_COLOR=%s FORCE_COLOR=%s CLICOLOR_FORCE=%s\n" "${NO_COLOR:-unset}" "${FORCE_COLOR:-unset}" "${CLICOLOR_FORCE:-unset}"
printf "err-only\n" >&2
if [ "$1" = "fail" ]; then
    exit 7
fi
"#,
        )
        .unwrap();
        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();

        let ok_out = run_noninteractive_command(&script, &["ok"], Duration::from_secs(2)).unwrap();
        assert!(ok_out.success);
        assert_eq!(ok_out.exit_code, Some(0));
        assert_eq!(
            ok_out.stdout.trim(),
            "NO_COLOR=1 FORCE_COLOR=unset CLICOLOR_FORCE=unset"
        );
        assert_eq!(ok_out.stderr.trim(), "err-only");

        let fail_out =
            run_noninteractive_command(&script, &["fail"], Duration::from_secs(2)).unwrap();
        assert!(!fail_out.success);
        assert_eq!(fail_out.exit_code, Some(7));
        assert_eq!(fail_out.stderr.trim(), "err-only");

        let timeout_err =
            run_noninteractive_command(&script, &["sleep"], Duration::from_millis(100))
                .unwrap_err();
        assert!(!timeout_err.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn test_run_noninteractive_command_does_not_hang_on_grandchild_pipe() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let script = dir.path().join("grandchild.sh");
        fs::write(
            &script,
            "#!/bin/sh\nsleep 5 &\nprintf \"parent-done\\n\"\nexit 0\n",
        )
        .unwrap();
        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();

        let start = Instant::now();
        let out = run_noninteractive_command(&script, &[], Duration::from_secs(5)).unwrap();
        let elapsed = start.elapsed();
        assert!(out.success);
        assert!(
            elapsed < Duration::from_millis(1500),
            "grandchild holding stdout open must not hang run_noninteractive_command (elapsed={elapsed:?})"
        );
    }

    #[test]
    fn test_collect_preview_messages_enforces_chronological_offset_after_first_user() {
        let lines = BoundedPreviewLines {
            head: vec![
                (0, b"before-user-assistant".to_vec()),
                (100, b"first-user".to_vec()),
                (200, b"after-user-assistant".to_vec()),
            ],
            tail: Vec::new(),
        };
        let msgs = collect_preview_messages(lines, 6, |raw| match raw {
            b"before-user-assistant" => Some(PreviewMessage {
                role: "助手".to_string(),
                text: "before".to_string(),
            }),
            b"first-user" => Some(PreviewMessage {
                role: "用户".to_string(),
                text: "first".to_string(),
            }),
            b"after-user-assistant" => Some(PreviewMessage {
                role: "助手".to_string(),
                text: "after".to_string(),
            }),
            _ => None,
        });
        assert_eq!(
            msgs,
            vec![
                PreviewMessage {
                    role: "用户".to_string(),
                    text: "first".to_string(),
                },
                PreviewMessage {
                    role: "助手".to_string(),
                    text: "after".to_string(),
                },
            ]
        );
    }

    #[test]
    fn test_resolve_home_root_normalizes_relative_path() {
        let resolved = resolve_home_root_from(Some(OsStr::new("./agy")), &[".gemini"]);
        assert!(resolved.is_absolute());
        assert!(!resolved.components().any(|c| matches!(c, std::path::Component::CurDir)));
        assert!(resolved.ends_with("agy"));
    }
}
