use chrono::{DateTime, Utc};
use clap::ValueEnum;
use serde::Serialize;
use std::cmp::Ordering;
use std::path::PathBuf;

/// Supported local session providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    Codex,
    Agy,
    Claude,
}

impl ProviderKind {
    /// Return the stable lowercase CLI/JSON identifier for this provider.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Agy => "agy",
            Self::Claude => "claude",
        }
    }

    /// Return the human-readable display label for this provider.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::Agy => "AGY",
            Self::Claude => "Claude Code",
        }
    }
}

impl std::fmt::Display for ProviderKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Action capabilities advertised by a provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderCapabilities {
    pub can_archive: bool,
    pub can_delete_official: bool,
    pub can_delete_local: bool,
    pub can_resume: bool,
    pub can_purge_project: bool,
}

/// Displayable metadata for one discovered local session.
#[derive(Debug, Clone, Serialize)]
pub struct Session {
    pub source: ProviderKind,
    pub updated: DateTime<Utc>,
    pub state: String,
    pub status: String,
    pub session_id: String,
    pub size_bytes: Option<u64>,
    pub size_error: Option<String>,
    pub title: String,
    pub cwd: String,
    pub path: Option<PathBuf>,
}

impl Session {
    /// Composite identity key across providers.
    pub fn key(&self) -> (ProviderKind, String) {
        (self.source, self.session_id.clone())
    }
}

/// One filesystem entry in a provider's data directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataEntry {
    pub source: ProviderKind,
    pub path: PathBuf,
    pub kind: &'static str,
    pub size_bytes: u64,
    pub updated: DateTime<Utc>,
    pub description: String,
    pub impact: String,
    pub basis: String,
    pub action: String,
    pub complete: bool,
    pub purge_target: Option<String>,
}

/// Result of discovering sessions from a single provider.
#[derive(Debug, Clone)]
pub struct DiscoveryResult {
    pub sessions: Vec<Session>,
    pub fallback_note: Option<String>,
}

/// Result of a provider action (delete, archive, purge).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionResult {
    pub ok: bool,
    pub detail: String,
}

/// Sort column for the sessions table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortKey {
    State,
    Size,
    Updated,
    Title,
    Cwd,
    Source,
}

impl SortKey {
    /// Return the short display label used in the context bar.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::State => "state",
            Self::Size => "size",
            Self::Updated => "updated",
            Self::Title => "title",
            Self::Cwd => "cwd",
            Self::Source => "source",
        }
    }
}

/// Sort column for the data directory table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataSortKey {
    Name,
    Size,
    Updated,
    Action,
}

impl DataSortKey {
    /// Return the short display label used in the context bar.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Size => "size",
            Self::Updated => "updated",
            Self::Action => "action",
        }
    }
}

fn order_dir(ord: Ordering, descending: bool) -> Ordering {
    if descending { ord.reverse() } else { ord }
}

fn contains_ci(haystack: &str, needle_lower: &str) -> bool {
    haystack.to_lowercase().contains(needle_lower)
}

fn entry_name_lower(entry: &DataEntry) -> String {
    entry
        .path
        .file_name()
        .map(|name| name.to_string_lossy().to_lowercase())
        .unwrap_or_else(|| entry.path.to_string_lossy().to_lowercase())
}

/// Filter sessions by optional provider source and search query, then sort.
pub fn filter_and_sort_sessions(
    sessions: &[Session],
    source_filter: Option<ProviderKind>,
    query: &str,
    sort_key: SortKey,
    descending: bool,
) -> Vec<Session> {
    let needle = query.trim().to_lowercase();
    let mut filtered: Vec<Session> = sessions
        .iter()
        .filter(|session| source_filter.is_none_or(|src| session.source == src))
        .filter(|session| {
            needle.is_empty()
                || contains_ci(session.source.as_str(), &needle)
                || contains_ci(&session.session_id, &needle)
                || contains_ci(&session.title, &needle)
                || contains_ci(&session.cwd, &needle)
                || contains_ci(&session.state, &needle)
                || contains_ci(&session.status, &needle)
        })
        .cloned()
        .collect();

    if sort_key == SortKey::Size {
        let (mut known, unknown): (Vec<Session>, Vec<Session>) =
            filtered.into_iter().partition(|s| s.size_bytes.is_some());
        known.sort_by(|a, b| order_dir(a.size_bytes.cmp(&b.size_bytes), descending));
        known.extend(unknown);
        return known;
    }

    filtered.sort_by(|a, b| {
        let ord = match sort_key {
            SortKey::State => a
                .state
                .to_lowercase()
                .cmp(&b.state.to_lowercase())
                .then_with(|| a.status.to_lowercase().cmp(&b.status.to_lowercase())),
            SortKey::Updated => a.updated.cmp(&b.updated),
            SortKey::Title => a.title.to_lowercase().cmp(&b.title.to_lowercase()),
            SortKey::Cwd => a.cwd.to_lowercase().cmp(&b.cwd.to_lowercase()),
            SortKey::Source => a.source.as_str().cmp(b.source.as_str()),
            SortKey::Size => unreachable!("handled above"),
        };
        order_dir(ord, descending)
    });
    filtered
}

/// Filter data directory entries by name substring and sort.
pub fn filter_and_sort_data(
    entries: &[DataEntry],
    query: &str,
    sort_key: DataSortKey,
    descending: bool,
) -> Vec<DataEntry> {
    let needle = query.trim().to_lowercase();
    let mut filtered: Vec<DataEntry> = entries
        .iter()
        .filter(|entry| needle.is_empty() || entry_name_lower(entry).contains(&needle))
        .cloned()
        .collect();

    filtered.sort_by(|a, b| {
        let ord = match sort_key {
            DataSortKey::Name => entry_name_lower(a).cmp(&entry_name_lower(b)),
            DataSortKey::Size => a.size_bytes.cmp(&b.size_bytes),
            DataSortKey::Updated => a.updated.cmp(&b.updated),
            DataSortKey::Action => a.action.cmp(&b.action),
        };
        order_dir(ord, descending)
    });
    filtered
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn make_session(
        source: ProviderKind,
        id: &str,
        size_bytes: Option<u64>,
        secs: i64,
        title: &str,
        cwd: &str,
    ) -> Session {
        Session {
            source,
            updated: Utc.timestamp_opt(secs, 0).single().unwrap(),
            state: "local".to_string(),
            status: "unknown".to_string(),
            session_id: id.to_string(),
            size_bytes,
            size_error: None,
            title: title.to_string(),
            cwd: cwd.to_string(),
            path: None,
        }
    }

    #[test]
    fn test_filter_and_sort_sessions_unknown_size_last() {
        let sessions = vec![
            make_session(ProviderKind::Codex, "c1", None, 100, "Unknown size", "/repo/a"),
            make_session(ProviderKind::Agy, "a1", Some(100), 200, "Small agy", "/repo/b"),
            make_session(ProviderKind::Claude, "cl1", Some(500), 300, "Large claude", "/repo/c"),
        ];

        let desc = filter_and_sort_sessions(&sessions, None, "", SortKey::Size, true);
        let desc_ids: Vec<&str> = desc.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(desc_ids, vec!["cl1", "a1", "c1"]);

        let asc = filter_and_sort_sessions(&sessions, None, "", SortKey::Size, false);
        let asc_ids: Vec<&str> = asc.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(asc_ids, vec!["a1", "cl1", "c1"]);

        let agy_only =
            filter_and_sort_sessions(&sessions, Some(ProviderKind::Agy), "", SortKey::Updated, true);
        assert_eq!(agy_only.len(), 1);
        assert_eq!(agy_only[0].session_id, "a1");
        assert_eq!(agy_only[0].key(), (ProviderKind::Agy, "a1".to_string()));

        let queried = filter_and_sort_sessions(&sessions, None, "CLAUDE", SortKey::Updated, true);
        assert_eq!(queried.len(), 1);
        assert_eq!(queried[0].session_id, "cl1");

        let by_source = filter_and_sort_sessions(&sessions, None, "", SortKey::Source, false);
        let src_ids: Vec<&str> = by_source.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(src_ids, vec!["a1", "cl1", "c1"]);
    }

    #[test]
    fn test_filter_and_sort_data() {
        let t1 = Utc.timestamp_opt(100, 0).single().unwrap();
        let t2 = Utc.timestamp_opt(200, 0).single().unwrap();
        let entries = vec![
            DataEntry {
                source: ProviderKind::Codex,
                path: PathBuf::from("/tmp/root/sessions"),
                kind: "目录",
                size_bytes: 200,
                updated: t1,
                description: String::new(),
                impact: String::new(),
                basis: String::new(),
                action: "会话".to_string(),
                complete: true,
                purge_target: None,
            },
            DataEntry {
                source: ProviderKind::Codex,
                path: PathBuf::from("/tmp/root/auth.json"),
                kind: "文件",
                size_bytes: 50,
                updated: t2,
                description: String::new(),
                impact: String::new(),
                basis: String::new(),
                action: "只读".to_string(),
                complete: true,
                purge_target: None,
            },
        ];

        let sorted = filter_and_sort_data(&entries, "", DataSortKey::Size, true);
        assert_eq!(sorted.len(), 2);
        assert_eq!(sorted[0].path.file_name().unwrap(), "sessions");

        let filtered = filter_and_sort_data(&entries, "AUTH", DataSortKey::Name, false);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].path.file_name().unwrap(), "auth.json");
    }

    #[test]
    fn test_provider_kind_metadata_and_sort_labels() {
        assert_eq!(ProviderKind::Codex.as_str(), "codex");
        assert_eq!(ProviderKind::Agy.as_str(), "agy");
        assert_eq!(ProviderKind::Claude.as_str(), "claude");
        assert_eq!(ProviderKind::Codex.label(), "Codex");
        assert_eq!(ProviderKind::Agy.label(), "AGY");
        assert_eq!(ProviderKind::Claude.label(), "Claude Code");
        assert_eq!(SortKey::Source.as_str(), "source");
        assert_eq!(DataSortKey::Action.as_str(), "action");
    }
}
