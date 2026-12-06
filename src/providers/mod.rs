pub mod codex;

use crate::models::{
    ActionResult, DataEntry, DiscoveryResult, ProviderCapabilities, ProviderKind, Session,
};
use std::path::{Path, PathBuf};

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
