pub mod agy;
pub mod claude;
pub mod codex;

pub use agy::AgyProvider;
pub use claude::ClaudeProvider;
pub use codex::CodexProvider;

use crate::models::{
    ActionResult, DataEntry, DiscoveryResult, ProviderCapabilities, ProviderKind, Session,
};
use std::fs;
use std::path::{Component, Path, PathBuf};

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

    /// Archive or unarchive one session when supported by the provider.
    fn toggle_archive(&self, session: &Session) -> ActionResult;

    /// Build the argument vector (`[program, arg1, ...]`) to resume a session.
    fn resume_command(&self, session: &Session) -> Result<Vec<String>, String>;

    /// List entries inside a directory under this provider's data root.
    fn list_data_entries(&self, directory: &Path) -> std::io::Result<Vec<DataEntry>>;

    /// Generate provider-specific disk usage advice for the current directory entries.
    fn data_advice(&self, entries: &[DataEntry]) -> Vec<String>;

    /// Execute or preview (`dry_run`) project-level cleanup when supported.
    fn purge_project(&self, target_path: &str, dry_run: bool) -> ActionResult;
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

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()))
        .map(PathBuf::from)
}

fn expand_tilde(path: &Path) -> PathBuf {
    let mut comps = path.components();
    if let Some(Component::Normal(first)) = comps.next()
        && first == "~"
        && let Some(home) = home_dir()
    {
        let mut expanded = home;
        for comp in comps {
            expanded.push(comp);
        }
        return expanded;
    }
    path.to_path_buf()
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn find_in_path(binary: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if is_executable(&candidate) {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            for ext in ["exe", "cmd", "bat"] {
                let with_ext = dir.join(format!("{binary}.{ext}"));
                if with_ext.is_file() {
                    return Some(with_ext);
                }
            }
        }
    }
    None
}

/// Resolve a provider root directory from `env_var` or default relative components under `$HOME`.
pub(crate) fn resolve_home_root(env_var: &str, default_parts: &[&str]) -> PathBuf {
    if let Some(val) = std::env::var_os(env_var).filter(|v| !v.is_empty()) {
        return expand_tilde(Path::new(&val));
    }
    let mut root = home_dir().unwrap_or_default();
    for part in default_parts {
        root.push(part);
    }
    root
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
}
