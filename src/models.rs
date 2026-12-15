use crate::fs_util::{canonical_directory, is_absolute_or_tilde, is_safe_session_id, shorten_home};
use chrono::{DateTime, Utc};
use clap::ValueEnum;
use serde::Serialize;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Supported local session providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    Codex,
    Agy,
    Claude,
    Dsh,
}

impl ProviderKind {
    /// Return the stable lowercase CLI/JSON identifier for this provider.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Agy => "agy",
            Self::Claude => "claude",
            Self::Dsh => "dsh",
        }
    }

    /// Return the human-readable display label for this provider.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::Agy => "AGY",
            Self::Claude => "Claude Code",
            Self::Dsh => "DSH",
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

/// Normalized runtime state across Codex, AGY, and Claude Code sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionRuntimeState {
    Running,
    Idle,
    Archived,
    Orphan,
    Unknown,
}

impl SessionRuntimeState {
    /// Return the stable lowercase string representation used in TUI/TSV/JSON.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Idle => "idle",
            Self::Archived => "archived",
            Self::Orphan => "orphan",
            Self::Unknown => "unknown",
        }
    }

    /// Return sort priority (`Running=4 .. Unknown=0`).
    pub fn priority_rank(&self) -> u8 {
        match self {
            Self::Running => 4,
            Self::Idle => 3,
            Self::Archived => 2,
            Self::Orphan => 1,
            Self::Unknown => 0,
        }
    }
}

/// Deletability classification under Scheme A delete policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeleteMode {
    Official,
    Local,
    BlockedRunning,
    NeedsLocalFlag,
    Unavailable,
}

impl DeleteMode {
    /// Return the stable snake_case identifier for TSV/JSON output.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Official => "official",
            Self::Local => "local",
            Self::BlockedRunning => "blocked_running",
            Self::NeedsLocalFlag => "needs_local_flag",
            Self::Unavailable => "unavailable",
        }
    }

    /// Return the compact Chinese label displayed in the TUI `DEL` column.
    pub fn tui_label(&self) -> &'static str {
        match self {
            Self::Official => "官方",
            Self::Local => "本地",
            Self::BlockedRunning => "禁删",
            Self::NeedsLocalFlag => "需授权",
            Self::Unavailable => "不可删",
        }
    }

    /// Return sort priority (`Official=4 .. Unavailable=0`).
    pub fn priority_rank(&self) -> u8 {
        match self {
            Self::Official => 4,
            Self::Local => 3,
            Self::NeedsLocalFlag => 2,
            Self::BlockedRunning => 1,
            Self::Unavailable => 0,
        }
    }

    /// Return true when the session is immediately deletable under the active policy.
    pub fn is_deletable(&self) -> bool {
        matches!(self, Self::Official | Self::Local)
    }
}

/// Evaluated deletability decision and human-readable explanation for one session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteAssessment {
    pub mode: DeleteMode,
    pub reason: String,
}

/// One bounded conversation turn displayed in the session detail overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewMessage {
    pub role: String,
    pub text: String,
}

/// Quick filter mode cycled with `f` in the TUI sessions view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QuickFilter {
    All,
    CurrentDir,
    Deletable,
    Running,
}

impl QuickFilter {
    /// Return the Chinese display label for the context bar.
    pub fn label(&self) -> &'static str {
        match self {
            Self::All => "全部",
            Self::CurrentDir => "当前目录",
            Self::Deletable => "可删除",
            Self::Running => "运行中",
        }
    }

    /// Cycle to the next quick filter mode.
    pub fn next(self) -> Self {
        match self {
            Self::All => Self::CurrentDir,
            Self::CurrentDir => Self::Deletable,
            Self::Deletable => Self::Running,
            Self::Running => Self::All,
        }
    }
}

/// Immutable discovery facts retained for DSH detail validation, never exported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DshMetadata {
    pub created: DateTime<Utc>,
    pub root_id: Option<(u64, u64)>,
    pub file_id: Option<(u64, u64)>,
    pub seeded: bool,
    pub history: usize,
    pub cached_title: bool,
    pub has_mtime: bool,
}

/// Displayable metadata for one discovered local session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Session {
    #[serde(skip)]
    pub dsh: Option<std::sync::Arc<DshMetadata>>,
    pub source: ProviderKind,
    pub updated: DateTime<Utc>,
    pub state: String,
    pub status: String,
    pub runtime_state: SessionRuntimeState,
    pub can_resume: bool,
    pub has_official_delete: bool,
    pub has_local_delete: bool,
    pub is_current_dir: bool,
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
    /// Only a verified, unchanged directory may reuse a stale snapshot after an I/O error.
    pub unreadable_root: Option<(u64, u64)>,
    pub sessions: Vec<Session>,
    pub fallback_note: Option<String>,
}

/// Result of a provider action (delete, archive, purge).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionResult {
    pub ok: bool,
    pub detail: String,
    pub updated_session: Option<Session>,
}

impl ActionResult {
    /// Construct a successful result with no replacement session.
    pub fn ok(detail: impl Into<String>) -> Self {
        Self {
            ok: true,
            detail: detail.into(),
            updated_session: None,
        }
    }

    /// Construct a failed result with an error detail message.
    pub fn err(detail: impl Into<String>) -> Self {
        Self {
            ok: false,
            detail: detail.into(),
            updated_session: None,
        }
    }

    /// Construct a successful result carrying a transitioned replacement session (e.g. AGY orphan).
    pub fn ok_updated(detail: impl Into<String>, session: Session) -> Self {
        Self {
            ok: true,
            detail: detail.into(),
            updated_session: Some(session),
        }
    }
}

/// Sort column for the sessions table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortKey {
    Smart,
    Status,
    Delete,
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
            Self::Smart => "smart",
            Self::Status => "status",
            Self::Delete => "delete",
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

fn evaluate_delete_mode(session: &Session, allow_local_delete: bool) -> DeleteMode {
    if session.source == ProviderKind::Dsh || !is_safe_session_id(&session.session_id) {
        return DeleteMode::Unavailable;
    }
    if session.runtime_state == SessionRuntimeState::Running {
        return DeleteMode::BlockedRunning;
    }
    if session.has_official_delete {
        return DeleteMode::Official;
    }
    if session.has_local_delete && session.path.is_some() {
        return if allow_local_delete {
            DeleteMode::Local
        } else {
            DeleteMode::NeedsLocalFlag
        };
    }
    DeleteMode::Unavailable
}

/// Single-source-of-truth delete policy evaluation (Scheme A) across TUI, CLI, and providers.
pub fn evaluate_delete_policy(session: &Session, allow_local_delete: bool) -> DeleteAssessment {
    let mode = evaluate_delete_mode(session, allow_local_delete);
    let reason = match mode {
        DeleteMode::Unavailable if session.source == ProviderKind::Dsh => "DSH 当前只读，可复制 ID 到 DSH 侧栏搜索".to_string(),
        DeleteMode::Unavailable if !is_safe_session_id(&session.session_id) => {
            "会话 ID 包含非法字符，拒绝删除".to_string()
        }
        DeleteMode::BlockedRunning => "会话正在运行，默认禁止删除".to_string(),
        DeleteMode::Official => {
            if session.runtime_state == SessionRuntimeState::Unknown {
                "可通过官方接口删除（注意：未能确认实时运行状态，执行前需逐次确认）".to_string()
            } else {
                "可通过官方接口删除".to_string()
            }
        }
        DeleteMode::Local => {
            if session.runtime_state == SessionRuntimeState::Unknown {
                "将删除本地文件/目录，且未能确认实时运行状态".to_string()
            } else {
                "已启用 --allow-local-delete，可执行受限本地删除".to_string()
            }
        }
        DeleteMode::NeedsLocalFlag => match session.source {
            ProviderKind::Dsh => "DSH 当前只读".to_string(),
            ProviderKind::Agy => {
                "仅剩 brain/ 残留目录；如需本地清理请加 --allow-local-delete".to_string()
            }
            ProviderKind::Claude => {
                "Claude Code 暂无官方单会话删除接口；可加 --allow-local-delete 本地删除，或在数据视图使用项目级 claude purge".to_string()
            }
            ProviderKind::Codex => {
                "暂无官方删除接口；如需本地清理请加 --allow-local-delete".to_string()
            }
        },
        DeleteMode::Unavailable => {
            if session.has_local_delete && session.path.is_none() {
                "缺少本地路径，不可删除".to_string()
            } else if session.source == ProviderKind::Agy {
                "当前 AGY 官方删除不可用（CLI 缺失、探测不完整、存在同前缀冲突或根目录不一致）"
                    .to_string()
            } else {
                "当前不支持删除该会话".to_string()
            }
        }
    };
    DeleteAssessment { mode, reason }
}

/// Annotate each session's `is_current_dir` field against `launch_cwd` using canonical path equality.
pub fn annotate_current_dir(sessions: &mut [Session], launch_cwd: Option<&Path>) {
    let Some(target) = launch_cwd else {
        for session in sessions {
            session.is_current_dir = false;
        }
        return;
    };
    let target_canon = canonical_directory(target);
    let mut cache: HashMap<String, bool> = HashMap::new();
    for session in sessions {
        let raw_cwd = session.cwd.as_str();
        if raw_cwd.is_empty() || !is_absolute_or_tilde(raw_cwd) {
            session.is_current_dir = false;
            continue;
        }
        let is_cur = if let Some(&matched) = cache.get(raw_cwd) {
            matched
        } else {
            let matched = canonical_directory(Path::new(raw_cwd)) == target_canon;
            cache.insert(raw_cwd.to_string(), matched);
            matched
        };
        session.is_current_dir = is_cur;
    }
}

fn del_group_matches(group: u8, mode: DeleteMode) -> bool {
    match group {
        0 => mode.is_deletable(),
        1 => mode == DeleteMode::Official,
        2 => mode == DeleteMode::Local,
        3 => mode == DeleteMode::BlockedRunning,
        4 => mode == DeleteMode::NeedsLocalFlag,
        5 => mode == DeleteMode::Unavailable,
        _ => false,
    }
}

fn matches_del_query(mode: DeleteMode, raw_val: &str) -> bool {
    let trimmed = raw_val.trim();
    if trimmed.is_empty() {
        return true;
    }
    match trimmed {
        "可删" | "可删除" => return del_group_matches(0, mode),
        "官方" => return del_group_matches(1, mode),
        "本地" => return del_group_matches(2, mode),
        "禁删" => return del_group_matches(3, mode),
        "需授权" => return del_group_matches(4, mode),
        "不可删" => return del_group_matches(5, mode),
        _ => {}
    }

    const EN_ALIASES: &[(&str, u8)] = &[
        ("ok", 0),
        ("yes", 0),
        ("official", 1),
        ("local", 2),
        ("blocked", 3),
        ("blocked_running", 3),
        ("running", 3),
        ("auth", 4),
        ("needs_local_flag", 4),
        ("unavailable", 5),
        ("no", 5),
    ];

    let lower = trimmed.to_lowercase();
    if let Some(&(_, group)) = EN_ALIASES.iter().find(|&&(alias, _)| alias == lower) {
        return del_group_matches(group, mode);
    }

    let mut matched_group: Option<u8> = None;
    for &(alias, group) in EN_ALIASES {
        if alias.starts_with(&lower) {
            match matched_group {
                None => matched_group = Some(group),
                Some(prev) if prev == group => {}
                Some(_) => return false,
            }
        }
    }
    matched_group.is_some_and(|group| del_group_matches(group, mode))
}

fn matches_query_term(session: &Session, term: &str, allow_local_delete: bool) -> bool {
    if let Some((raw_prefix, rest)) = term.split_once(':') {
        match raw_prefix.to_ascii_lowercase().as_str() {
            "src" | "source" => {
                if rest.is_empty() {
                    return true;
                }
                let needle = rest.to_lowercase();
                return contains_ci(session.source.as_str(), &needle);
            }
            "status" => {
                if rest.is_empty() {
                    return true;
                }
                let needle = rest.to_lowercase();
                return contains_ci(session.runtime_state.as_str(), &needle)
                    || contains_ci(&session.status, &needle);
            }
            "state" => {
                if rest.is_empty() {
                    return true;
                }
                let needle = rest.to_lowercase();
                return contains_ci(&session.state, &needle);
            }
            "del" => {
                return matches_del_query(evaluate_delete_mode(session, allow_local_delete), rest);
            }
            "cwd" => {
                if rest.is_empty() {
                    return true;
                }
                if rest == "." || rest.eq_ignore_ascii_case("here") {
                    return session.is_current_dir;
                }
                let needle = rest.to_lowercase();
                let short_cwd = shorten_home(&session.cwd);
                return contains_ci(&session.cwd, &needle) || contains_ci(&short_cwd, &needle);
            }
            _ => {}
        }
    }

    let needle = term.to_lowercase();
    let short_cwd = shorten_home(&session.cwd);
    let del_label = evaluate_delete_mode(session, allow_local_delete).tui_label();
    contains_ci(session.source.as_str(), &needle)
        || contains_ci(&session.session_id, &needle)
        || contains_ci(&session.title, &needle)
        || contains_ci(&session.cwd, &needle)
        || contains_ci(&short_cwd, &needle)
        || contains_ci(&session.state, &needle)
        || contains_ci(&session.status, &needle)
        || contains_ci(session.runtime_state.as_str(), &needle)
        || contains_ci(del_label, &needle)
        || (session.source == ProviderKind::Dsh
            && (contains_ci("只读", &needle) || contains_ci("未探测", &needle)))
}

/// Filter sessions by optional source, quick filter, and multi-term search query, then sort.
pub fn filter_and_sort_sessions(
    sessions: &[Session],
    source_filter: Option<ProviderKind>,
    quick_filter: QuickFilter,
    query: &str,
    sort_key: SortKey,
    descending: bool,
    allow_local_delete: bool,
) -> Vec<Session> {
    let terms: Vec<&str> = query.split_whitespace().collect();
    let mut filtered: Vec<Session> = sessions
        .iter()
        .filter(|session| source_filter.is_none_or(|src| session.source == src))
        .filter(|session| match quick_filter {
            QuickFilter::All => true,
            QuickFilter::CurrentDir => session.is_current_dir,
            QuickFilter::Deletable => {
                evaluate_delete_mode(session, allow_local_delete).is_deletable()
            }
            QuickFilter::Running => session.runtime_state == SessionRuntimeState::Running,
        })
        .filter(|session| {
            terms
                .iter()
                .all(|term| matches_query_term(session, term, allow_local_delete))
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

    filtered.sort_by(|a, b| match sort_key {
        SortKey::Smart => b
            .is_current_dir
            .cmp(&a.is_current_dir)
            .then_with(|| order_dir(a.updated.cmp(&b.updated), descending)),
        SortKey::Status => order_dir(
            a.runtime_state
                .priority_rank()
                .cmp(&b.runtime_state.priority_rank()),
            descending,
        )
        .then_with(|| b.updated.cmp(&a.updated)),
        SortKey::Delete => order_dir(
            evaluate_delete_mode(a, allow_local_delete)
                .priority_rank()
                .cmp(&evaluate_delete_mode(b, allow_local_delete).priority_rank()),
            descending,
        )
        .then_with(|| b.updated.cmp(&a.updated)),
        SortKey::Updated => order_dir(a.updated.cmp(&b.updated), descending),
        SortKey::Title => order_dir(
            a.title.to_lowercase().cmp(&b.title.to_lowercase()),
            descending,
        ),
        SortKey::Cwd => order_dir(a.cwd.to_lowercase().cmp(&b.cwd.to_lowercase()), descending),
        SortKey::Source => order_dir(a.source.as_str().cmp(b.source.as_str()), descending),
        SortKey::Size => unreachable!("handled above"),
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
            dsh: None,
            source,
            updated: Utc.timestamp_opt(secs, 0).single().unwrap(),
            state: "local".to_string(),
            status: "unknown".to_string(),
            runtime_state: SessionRuntimeState::Unknown,
            can_resume: true,
            has_official_delete: false,
            has_local_delete: false,
            is_current_dir: false,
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
            make_session(
                ProviderKind::Codex,
                "c1",
                None,
                100,
                "Unknown size",
                "/repo/a",
            ),
            make_session(
                ProviderKind::Agy,
                "a1",
                Some(100),
                200,
                "Small agy",
                "/repo/b",
            ),
            make_session(
                ProviderKind::Claude,
                "cl1",
                Some(500),
                300,
                "Large claude",
                "/repo/c",
            ),
        ];

        let desc = filter_and_sort_sessions(
            &sessions,
            None,
            QuickFilter::All,
            "",
            SortKey::Size,
            true,
            false,
        );
        let desc_ids: Vec<&str> = desc.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(desc_ids, vec!["cl1", "a1", "c1"]);

        let asc = filter_and_sort_sessions(
            &sessions,
            None,
            QuickFilter::All,
            "",
            SortKey::Size,
            false,
            false,
        );
        let asc_ids: Vec<&str> = asc.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(asc_ids, vec!["a1", "cl1", "c1"]);

        let agy_only = filter_and_sort_sessions(
            &sessions,
            Some(ProviderKind::Agy),
            QuickFilter::All,
            "",
            SortKey::Updated,
            true,
            false,
        );
        assert_eq!(agy_only.len(), 1);
        assert_eq!(agy_only[0].session_id, "a1");
        assert_eq!(agy_only[0].key(), (ProviderKind::Agy, "a1".to_string()));

        let queried = filter_and_sort_sessions(
            &sessions,
            None,
            QuickFilter::All,
            "CLAUDE",
            SortKey::Updated,
            true,
            false,
        );
        assert_eq!(queried.len(), 1);
        assert_eq!(queried[0].session_id, "cl1");

        let by_source = filter_and_sort_sessions(
            &sessions,
            None,
            QuickFilter::All,
            "",
            SortKey::Source,
            false,
            false,
        );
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
        assert_eq!(SortKey::Smart.as_str(), "smart");
        assert_eq!(SortKey::Status.as_str(), "status");
        assert_eq!(SortKey::Delete.as_str(), "delete");
        assert_eq!(SortKey::Source.as_str(), "source");
        assert_eq!(DataSortKey::Action.as_str(), "action");

        let mut q = QuickFilter::All;
        assert_eq!(q.label(), "全部");
        q = q.next();
        assert_eq!(q, QuickFilter::CurrentDir);
        assert_eq!(q.label(), "当前目录");
        q = q.next();
        assert_eq!(q, QuickFilter::Deletable);
        assert_eq!(q.label(), "可删除");
        q = q.next();
        assert_eq!(q, QuickFilter::Running);
        assert_eq!(q.label(), "运行中");
        q = q.next();
        assert_eq!(q, QuickFilter::All);

        assert!(ActionResult::ok("done").ok);
        assert!(!ActionResult::err("fail").ok);
        let sample = make_session(ProviderKind::Agy, "a1", None, 10, "t", "");
        let updated_res = ActionResult::ok_updated("orphan", sample.clone());
        assert!(updated_res.ok);
        assert_eq!(updated_res.updated_session, Some(sample));
    }

    #[test]
    fn test_annotate_current_dir_and_quick_filters() {
        let dir = tempfile::TempDir::new().unwrap();
        let sub = dir.path().join("proj");
        std::fs::create_dir_all(&sub).unwrap();
        let uncanon_sub = dir.path().join("proj").join(".");

        let mut s_match = make_session(
            ProviderKind::Codex,
            "s-match",
            None,
            100,
            "match",
            &uncanon_sub.to_string_lossy(),
        );
        s_match.runtime_state = SessionRuntimeState::Running;
        let mut s_empty_cwd = make_session(ProviderKind::Agy, "s-empty", None, 200, "empty", "");
        s_empty_cwd.has_local_delete = true;
        s_empty_cwd.path = Some(PathBuf::from("/tmp/x"));
        let s_other = make_session(
            ProviderKind::Claude,
            "s-other",
            None,
            300,
            "other",
            "/elsewhere",
        );

        let mut sessions = vec![s_match, s_empty_cwd, s_other];
        annotate_current_dir(&mut sessions, Some(&sub));
        assert!(sessions[0].is_current_dir);
        assert!(!sessions[1].is_current_dir);
        assert!(!sessions[2].is_current_dir);

        let cur_only = filter_and_sort_sessions(
            &sessions,
            None,
            QuickFilter::CurrentDir,
            "",
            SortKey::Updated,
            true,
            false,
        );
        assert_eq!(cur_only.len(), 1);
        assert_eq!(cur_only[0].session_id, "s-match");

        let running_only = filter_and_sort_sessions(
            &sessions,
            None,
            QuickFilter::Running,
            "",
            SortKey::Updated,
            true,
            false,
        );
        assert_eq!(running_only.len(), 1);
        assert_eq!(running_only[0].session_id, "s-match");

        let deletable_local = filter_and_sort_sessions(
            &sessions,
            None,
            QuickFilter::Deletable,
            "",
            SortKey::Updated,
            true,
            true,
        );
        assert_eq!(deletable_local.len(), 1);
        assert_eq!(deletable_local[0].session_id, "s-empty");

        annotate_current_dir(&mut sessions, None);
        assert!(sessions.iter().all(|s| !s.is_current_dir));
    }

    #[test]
    fn test_evaluate_delete_policy_scheme_a() {
        let mut s = make_session(ProviderKind::Codex, "../bad", None, 100, "t", "/repo");
        s.has_official_delete = true;
        assert_eq!(
            evaluate_delete_policy(&s, true).mode,
            DeleteMode::Unavailable
        );

        s.session_id = "valid-id".to_string();
        s.runtime_state = SessionRuntimeState::Running;
        assert_eq!(
            evaluate_delete_policy(&s, true).mode,
            DeleteMode::BlockedRunning
        );

        s.runtime_state = SessionRuntimeState::Idle;
        assert_eq!(evaluate_delete_policy(&s, false).mode, DeleteMode::Official);

        s.runtime_state = SessionRuntimeState::Unknown;
        let off_unknown = evaluate_delete_policy(&s, false);
        assert_eq!(off_unknown.mode, DeleteMode::Official);
        assert_eq!(off_unknown.mode.tui_label(), "官方");
        assert!(off_unknown.mode.is_deletable());
        assert!(off_unknown.reason.contains("未能确认实时运行状态"));

        s.source = ProviderKind::Claude;
        s.has_official_delete = false;
        s.has_local_delete = true;
        s.path = Some(PathBuf::from("/tmp/claude/s.jsonl"));
        let local_unknown = evaluate_delete_policy(&s, true);
        assert_eq!(local_unknown.mode, DeleteMode::Local);
        assert_eq!(local_unknown.mode.tui_label(), "本地");
        assert!(local_unknown.mode.is_deletable());
        assert!(local_unknown.reason.contains("未能确认实时运行状态"));

        let needs_flag = evaluate_delete_policy(&s, false);
        assert_eq!(needs_flag.mode, DeleteMode::NeedsLocalFlag);
        assert_eq!(needs_flag.mode.tui_label(), "需授权");
        assert!(!needs_flag.mode.is_deletable());

        s.has_local_delete = false;
        let unavail = evaluate_delete_policy(&s, true);
        assert_eq!(unavail.mode, DeleteMode::Unavailable);
        assert_eq!(unavail.mode.tui_label(), "不可删");
        assert!(!unavail.mode.is_deletable());
    }

    #[test]
    fn test_smart_sort_and_priority_polarity() {
        let mut cur_old = make_session(ProviderKind::Codex, "cur-old", None, 100, "a", "/cur");
        cur_old.is_current_dir = true;
        let mut cur_new = make_session(ProviderKind::Codex, "cur-new", None, 200, "b", "/cur");
        cur_new.is_current_dir = true;
        let other_newest = make_session(ProviderKind::Agy, "other-new", None, 500, "c", "/other");
        let other_oldest = make_session(ProviderKind::Claude, "other-old", None, 50, "d", "/other");

        let sessions = vec![
            other_oldest.clone(),
            cur_old.clone(),
            other_newest.clone(),
            cur_new.clone(),
        ];

        let smart_desc = filter_and_sort_sessions(
            &sessions,
            None,
            QuickFilter::All,
            "",
            SortKey::Smart,
            true,
            false,
        );
        let ids_desc: Vec<&str> = smart_desc.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(
            ids_desc,
            vec!["cur-new", "cur-old", "other-new", "other-old"]
        );

        let smart_asc = filter_and_sort_sessions(
            &sessions,
            None,
            QuickFilter::All,
            "",
            SortKey::Smart,
            false,
            false,
        );
        let ids_asc: Vec<&str> = smart_asc.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(
            ids_asc,
            vec!["cur-old", "cur-new", "other-old", "other-new"]
        );

        // Fallback when no current-dir session exists
        let mut no_cur = sessions.clone();
        for s in &mut no_cur {
            s.is_current_dir = false;
        }
        let fallback = filter_and_sort_sessions(
            &no_cur,
            None,
            QuickFilter::All,
            "",
            SortKey::Smart,
            true,
            false,
        );
        let ids_fb: Vec<&str> = fallback.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(ids_fb, vec!["other-new", "cur-new", "cur-old", "other-old"]);

        // Status priority polarity (desc=true -> Running first, Unknown last)
        let mut s_run = make_session(ProviderKind::Codex, "run", None, 100, "r", "/a");
        s_run.runtime_state = SessionRuntimeState::Running;
        let mut s_idle = make_session(ProviderKind::Codex, "idle", None, 300, "i", "/a");
        s_idle.runtime_state = SessionRuntimeState::Idle;
        let mut s_arch = make_session(ProviderKind::Codex, "arch", None, 200, "a", "/a");
        s_arch.runtime_state = SessionRuntimeState::Archived;
        let mut s_orp = make_session(ProviderKind::Agy, "orp", None, 400, "o", "/a");
        s_orp.runtime_state = SessionRuntimeState::Orphan;
        let mut s_unk = make_session(ProviderKind::Claude, "unk", None, 500, "u", "/a");
        s_unk.runtime_state = SessionRuntimeState::Unknown;

        let by_status = filter_and_sort_sessions(
            &[s_unk, s_orp, s_arch, s_idle, s_run],
            None,
            QuickFilter::All,
            "",
            SortKey::Status,
            true,
            false,
        );
        let status_ids: Vec<&str> = by_status.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(status_ids, vec!["run", "idle", "arch", "orp", "unk"]);

        // Delete priority polarity (desc=true -> Official first, Unavailable last)
        let mut d_off = make_session(ProviderKind::Codex, "off", None, 100, "1", "/a");
        d_off.runtime_state = SessionRuntimeState::Idle;
        d_off.has_official_delete = true;
        let mut d_loc = make_session(ProviderKind::Claude, "loc", None, 200, "2", "/a");
        d_loc.runtime_state = SessionRuntimeState::Idle;
        d_loc.has_local_delete = true;
        d_loc.path = Some(PathBuf::from("/tmp/loc.jsonl"));
        let mut d_blk = make_session(ProviderKind::Codex, "blk", None, 300, "3", "/a");
        d_blk.runtime_state = SessionRuntimeState::Running;
        d_blk.has_official_delete = true;
        let mut d_unavail = make_session(ProviderKind::Agy, "unavail", None, 400, "4", "/a");
        d_unavail.runtime_state = SessionRuntimeState::Idle;

        let by_del = filter_and_sort_sessions(
            &[d_unavail, d_blk, d_loc, d_off],
            None,
            QuickFilter::All,
            "",
            SortKey::Delete,
            true,
            true,
        );
        let del_ids: Vec<&str> = by_del.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(del_ids, vec!["off", "loc", "blk", "unavail"]);
    }

    #[test]
    fn test_multi_term_and_prefix_search() {
        let mut codex_idle = make_session(
            ProviderKind::Codex,
            "cx-1",
            None,
            300,
            "Fix bug https://example.com",
            "/repo/codu",
        );
        codex_idle.state = "active".to_string();
        codex_idle.status = "idle".to_string();
        codex_idle.runtime_state = SessionRuntimeState::Idle;
        codex_idle.has_official_delete = true;
        codex_idle.is_current_dir = true;

        let mut agy_unavail = make_session(
            ProviderKind::Agy,
            "ag-1",
            None,
            200,
            "Design docs",
            "/tmp/other",
        );
        agy_unavail.state = "local".to_string();
        agy_unavail.status = "unknown".to_string();
        agy_unavail.runtime_state = SessionRuntimeState::Unknown;

        let mut claude_local = make_session(
            ProviderKind::Claude,
            "cl-1",
            None,
            100,
            "Refactor parser",
            "/repo/other",
        );
        claude_local.state = "local".to_string();
        claude_local.status = "idle".to_string();
        claude_local.runtime_state = SessionRuntimeState::Idle;
        claude_local.has_local_delete = true;
        claude_local.path = Some(PathBuf::from("/tmp/cl-1.jsonl"));

        let sessions = vec![
            codex_idle.clone(),
            agy_unavail.clone(),
            claude_local.clone(),
        ];

        // Multi-term AND + src:agy
        let agy_docs = filter_and_sort_sessions(
            &sessions,
            None,
            QuickFilter::All,
            "src:agy docs",
            SortKey::Updated,
            true,
            false,
        );
        assert_eq!(agy_docs.len(), 1);
        assert_eq!(agy_docs[0].session_id, "ag-1");

        // status:active must NOT match idle Codex (state="active", runtime_state=Idle)
        let status_active = filter_and_sort_sessions(
            &sessions,
            None,
            QuickFilter::All,
            "status:active",
            SortKey::Updated,
            true,
            false,
        );
        assert!(status_active.is_empty());

        // state:active MUST match Codex state="active"
        let state_active = filter_and_sort_sessions(
            &sessions,
            None,
            QuickFilter::All,
            "state:active",
            SortKey::Updated,
            true,
            false,
        );
        assert_eq!(state_active.len(), 1);
        assert_eq!(state_active[0].session_id, "cx-1");

        // del:可删 matches Official|Local (with allow_local_delete=true) and NOT Unavailable ("不可删")
        let del_ok = filter_and_sort_sessions(
            &sessions,
            None,
            QuickFilter::All,
            "del:可删",
            SortKey::Updated,
            true,
            true,
        );
        let del_ok_ids: Vec<&str> = del_ok.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(del_ok_ids, vec!["cx-1", "cl-1"]);

        // del:不可删 matches only Unavailable
        let del_unavail = filter_and_sort_sessions(
            &sessions,
            None,
            QuickFilter::All,
            "del:不可删",
            SortKey::Updated,
            true,
            true,
        );
        assert_eq!(del_unavail.len(), 1);
        assert_eq!(del_unavail[0].session_id, "ag-1");

        // cwd:. matches is_current_dir
        let cwd_dot = filter_and_sort_sessions(
            &sessions,
            None,
            QuickFilter::All,
            "cwd:.",
            SortKey::Updated,
            true,
            false,
        );
        assert_eq!(cwd_dot.len(), 1);
        assert_eq!(cwd_dot[0].session_id, "cx-1");

        // cwd:~/... matches shorten_home
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            let mut home_session = agy_unavail.clone();
            home_session.session_id = "home-1".to_string();
            home_session.cwd = PathBuf::from(home)
                .join("work")
                .join("app")
                .to_string_lossy()
                .into_owned();
            let res = filter_and_sort_sessions(
                &[home_session, codex_idle.clone()],
                None,
                QuickFilter::All,
                "cwd:~/work",
                SortKey::Updated,
                true,
                false,
            );
            assert_eq!(res.len(), 1);
            assert_eq!(res[0].session_id, "home-1");
        }

        // Empty prefix src: / del: acts as no-op
        let noop_prefix = filter_and_sort_sessions(
            &sessions,
            None,
            QuickFilter::All,
            "src: del:",
            SortKey::Updated,
            true,
            false,
        );
        assert_eq!(noop_prefix.len(), 3);

        // Non-whitelisted colon token https://example.com falls through to plain search
        let url_search = filter_and_sort_sessions(
            &sessions,
            None,
            QuickFilter::All,
            "https://example.com",
            SortKey::Updated,
            true,
            false,
        );
        assert_eq!(url_search.len(), 1);
        assert_eq!(url_search[0].session_id, "cx-1");

        // `del:可删除` aligns with QuickFilter::Deletable.label()
        let del_full_label = filter_and_sort_sessions(
            &sessions,
            None,
            QuickFilter::All,
            "del:可删除",
            SortKey::Updated,
            true,
            true,
        );
        let del_full_ids: Vec<&str> = del_full_label
            .iter()
            .map(|s| s.session_id.as_str())
            .collect();
        assert_eq!(del_full_ids, vec!["cx-1", "cl-1"]);
    }

    #[test]
    fn test_annotate_current_dir_rejects_relative_cwd_dot() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut sessions = vec![
            make_session(ProviderKind::Codex, "rel-dot", None, 100, "dot", "."),
            make_session(
                ProviderKind::Codex,
                "rel-sub",
                None,
                100,
                "sub",
                "subdir/proj",
            ),
            make_session(
                ProviderKind::Codex,
                "abs-match",
                None,
                100,
                "abs",
                &dir.path().to_string_lossy(),
            ),
        ];
        annotate_current_dir(&mut sessions, Some(dir.path()));
        assert!(
            !sessions[0].is_current_dir,
            "relative `.` must never match launch_cwd"
        );
        assert!(
            !sessions[1].is_current_dir,
            "relative path must never match launch_cwd"
        );
        assert!(sessions[2].is_current_dir);
    }
}
