use crate::fs_util::{
    canonical_directory, data_size, fit_text, fit_text_end, human_size, session_column_widths,
    session_size_summary, shorten_home,
};
use crate::models::{
    DataEntry, DataSortKey, ProviderKind, QuickFilter, Session, SortKey, filter_and_sort_data,
    filter_and_sort_sessions,
};
use crate::providers::Provider;
use chrono::{DateTime, Local, Utc};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use ratatui::{Frame, Terminal};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const SESSION_SORT_ORDER: [SortKey; 6] = [
    SortKey::Status,
    SortKey::Size,
    SortKey::Updated,
    SortKey::Title,
    SortKey::Cwd,
    SortKey::Source,
];

const DATA_SORT_ORDER: [DataSortKey; 4] = [
    DataSortKey::Name,
    DataSortKey::Size,
    DataSortKey::Updated,
    DataSortKey::Action,
];

/// Active top-level TUI view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveView {
    Sessions,
    Data,
}

/// Virtual top-level row representing an enabled provider's data root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtualRootEntry {
    pub provider_idx: usize,
    pub source: ProviderKind,
    pub label: &'static str,
    pub root: PathBuf,
    pub size_bytes: u64,
    pub complete: bool,
    pub updated: DateTime<Utc>,
    pub status: &'static str,
}

/// Prepared interactive resume command and optional working directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeRequest {
    pub command: Vec<String>,
    pub cwd: Option<PathBuf>,
}

/// Active modal overlay rendered above the main table.
#[derive(Debug, Clone)]
pub enum Overlay {
    SessionDetail(Session),
    DataDetail(DataEntry),
    Help,
    DataAdvice {
        title: String,
        lines: Vec<String>,
    },
    ConfirmDeleteOfficial {
        targets: Vec<Session>,
        skipped_unsupported: usize,
        size_summary: String,
    },
    ConfirmDeleteLocal {
        official_targets: Vec<Session>,
        local_targets: Vec<Session>,
        skipped_unsupported: usize,
        size_summary: String,
    },
    ConfirmPurge {
        provider_idx: usize,
        target_path: String,
        preview: String,
    },
}

/// Pure, testable state machine for the interactive `codu` TUI.
pub struct TuiApp {
    pub providers: Vec<Box<dyn Provider>>,
    pub sessions: Vec<Session>,
    pub allow_local_delete: bool,
    pub marked: HashSet<(ProviderKind, String)>,

    pub view: ActiveView,
    pub overlay: Option<Overlay>,

    pub source_filter: Option<ProviderKind>,
    pub session_query: String,
    pub session_sort: SortKey,
    pub session_desc: bool,
    pub session_selected: usize,
    pub session_offset: usize,

    pub data_provider_idx: Option<usize>,
    pub data_dir: Option<PathBuf>,
    pub data_entries: Vec<DataEntry>,
    pub data_advice_cache: HashMap<usize, Vec<String>>,
    pub data_query: String,
    pub data_sort: DataSortKey,
    pub data_desc: bool,
    pub data_selected: usize,
    pub data_offset: usize,
    pub virtual_roots: Vec<VirtualRootEntry>,

    pub search_active: bool,
    pub search_input: String,

    pub delete_confirm_all: bool,
    pub status_message: Option<String>,
    pub should_quit: bool,
    pub pending_resume: Option<ResumeRequest>,
}

impl TuiApp {
    /// Construct a new TUI state machine.
    pub fn new(
        providers: Vec<Box<dyn Provider>>,
        sessions: Vec<Session>,
        allow_local_delete: bool,
    ) -> Self {
        let (data_provider_idx, data_dir) = if providers.len() == 1 {
            (Some(0), Some(providers[0].root_dir()))
        } else {
            (None, None)
        };

        Self {
            providers,
            sessions,
            allow_local_delete,
            marked: HashSet::new(),
            view: ActiveView::Sessions,
            overlay: None,
            source_filter: None,
            session_query: String::new(),
            session_sort: SortKey::Updated,
            session_desc: true,
            session_selected: 0,
            session_offset: 0,
            data_provider_idx,
            data_dir,
            data_entries: Vec::new(),
            data_advice_cache: HashMap::new(),
            data_query: String::new(),
            data_sort: DataSortKey::Size,
            data_desc: true,
            data_selected: 0,
            data_offset: 0,
            virtual_roots: Vec::new(),
            search_active: false,
            search_input: String::new(),
            delete_confirm_all: false,
            status_message: None,
            should_quit: false,
            pending_resume: None,
        }
    }

    fn provider_for(&self, kind: ProviderKind) -> Option<&dyn Provider> {
        self.providers
            .iter()
            .find(|p| p.kind() == kind)
            .map(|p| p.as_ref())
    }

    /// Return currently visible sessions after source filter, search query, and sorting.
    pub fn visible_sessions(&self) -> Vec<Session> {
        filter_and_sort_sessions(
            &self.sessions,
            self.source_filter,
            QuickFilter::All,
            &self.session_query,
            self.session_sort,
            self.session_desc,
            self.allow_local_delete,
        )
    }

    /// Return currently visible virtual provider roots (when at multi-root top level).
    pub fn visible_virtual_roots(&self) -> Vec<VirtualRootEntry> {
        let needle = self.data_query.trim().to_lowercase();
        let mut items: Vec<VirtualRootEntry> = self
            .virtual_roots
            .iter()
            .filter(|entry| {
                needle.is_empty()
                    || entry.label.to_lowercase().contains(&needle)
                    || entry.source.as_str().contains(&needle)
                    || entry.root.to_string_lossy().to_lowercase().contains(&needle)
            })
            .cloned()
            .collect();

        items.sort_by(|a, b| {
            let ord = match self.data_sort {
                DataSortKey::Name => a.label.to_lowercase().cmp(&b.label.to_lowercase()),
                DataSortKey::Size => a.size_bytes.cmp(&b.size_bytes),
                DataSortKey::Updated => a.updated.cmp(&b.updated),
                DataSortKey::Action => a.status.cmp(b.status),
            };
            if self.data_desc { ord.reverse() } else { ord }
        });
        items
    }

    /// Return currently visible data directory entries (when inside a provider root).
    pub fn visible_data_entries(&self) -> Vec<DataEntry> {
        filter_and_sort_data(
            &self.data_entries,
            &self.data_query,
            self.data_sort,
            self.data_desc,
        )
    }

    /// Build the resume command and optional working directory for a session.
    ///
    /// Sets `cwd` to `Some(session.cwd)` only when `session.cwd` is an existing directory on disk.
    pub fn build_resume_request(&self, session: &Session) -> Result<ResumeRequest, String> {
        let provider = self
            .provider_for(session.source)
            .ok_or_else(|| format!("未找到 {} provider", session.source.label()))?;
        let command = provider.resume_command(session)?;
        if command.is_empty() {
            return Err("恢复命令为空".to_string());
        }
        let cwd = if !session.cwd.is_empty() && Path::new(&session.cwd).is_dir() {
            Some(PathBuf::from(&session.cwd))
        } else {
            None
        };
        Ok(ResumeRequest { command, cwd })
    }

    /// Refresh the current Data view entries (virtual provider roots or current directory).
    pub fn refresh_data_view(&mut self) {
        if let Some(idx) = self.data_provider_idx {
            let Some(provider) = self.providers.get(idx) else {
                self.data_entries.clear();
                return;
            };
            let root = provider.root_dir();
            let dir = self.data_dir.clone().unwrap_or_else(|| root.clone());
            match provider.list_data_entries(&dir) {
                Ok(entries) => {
                    if dir == root {
                        self.data_advice_cache
                            .insert(idx, provider.data_advice(&entries));
                    }
                    self.data_entries = entries;
                }
                Err(err) => {
                    self.data_entries.clear();
                    self.status_message = Some(format!("读取目录失败：{err}"));
                }
            }
            let count = self.visible_data_entries().len();
            self.clamp_data_selection(count);
        } else {
            let mut roots = Vec::with_capacity(self.providers.len());
            for (idx, provider) in self.providers.iter().enumerate() {
                let root = provider.root_dir();
                let (size_bytes, complete, updated, status) = if root.exists() {
                    let (size, ok) = data_size(&root, &mut HashSet::new());
                    let mtime = fs::metadata(&root)
                        .and_then(|m| m.modified())
                        .map(DateTime::<Utc>::from)
                        .unwrap_or_else(|_| DateTime::<Utc>::from_timestamp(0, 0).unwrap());
                    let status = if ok { "根目录" } else { "部分不可读" };
                    (size, ok, mtime, status)
                } else {
                    (
                        0,
                        true,
                        DateTime::<Utc>::from_timestamp(0, 0).unwrap(),
                        "不存在",
                    )
                };
                roots.push(VirtualRootEntry {
                    provider_idx: idx,
                    source: provider.kind(),
                    label: provider.label(),
                    root,
                    size_bytes,
                    complete,
                    updated,
                    status,
                });
            }
            self.virtual_roots = roots;
            let count = self.visible_virtual_roots().len();
            self.clamp_data_selection(count);
        }
    }

    fn clamp_session_selection(&mut self, count: usize) {
        if count == 0 {
            self.session_selected = 0;
            self.session_offset = 0;
        } else if self.session_selected >= count {
            self.session_selected = count - 1;
        }
    }

    fn clamp_data_selection(&mut self, count: usize) {
        if count == 0 {
            self.data_selected = 0;
            self.data_offset = 0;
        } else if self.data_selected >= count {
            self.data_selected = count - 1;
        }
    }

    /// Process a single keyboard event.
    pub fn handle_key(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c')) {
            self.should_quit = true;
            return;
        }

        if self.search_active {
            self.handle_search_key(key);
            return;
        }

        if self.overlay.is_some() {
            self.handle_overlay_key(key);
            return;
        }

        self.status_message = None;

        match key.code {
            KeyCode::Tab => {
                self.view = match self.view {
                    ActiveView::Sessions => {
                        self.refresh_data_view();
                        ActiveView::Data
                    }
                    ActiveView::Data => ActiveView::Sessions,
                };
            }
            KeyCode::Char('q') => {
                self.should_quit = true;
            }
            KeyCode::Char('?') => {
                self.overlay = Some(Overlay::Help);
            }
            KeyCode::Char('/') => {
                self.search_active = true;
                self.search_input = match self.view {
                    ActiveView::Sessions => self.session_query.clone(),
                    ActiveView::Data => self.data_query.clone(),
                };
            }
            KeyCode::Esc => match self.view {
                ActiveView::Sessions => {
                    if !self.session_query.is_empty() {
                        self.session_query.clear();
                        self.session_selected = 0;
                        self.session_offset = 0;
                    }
                }
                ActiveView::Data => {
                    if !self.data_query.is_empty() {
                        self.data_query.clear();
                        self.data_selected = 0;
                        self.data_offset = 0;
                    }
                }
            },
            _ => match self.view {
                ActiveView::Sessions => self.handle_sessions_key(key),
                ActiveView::Data => self.handle_data_key(key),
            },
        }
    }

    fn handle_search_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Enter => {
                self.apply_search_text(self.search_input.clone());
                self.search_active = false;
            }
            KeyCode::Esc => {
                self.search_input.clear();
                self.apply_search_text(String::new());
                self.search_active = false;
            }
            KeyCode::Backspace => {
                self.search_input.pop();
                self.apply_search_text(self.search_input.clone());
            }
            KeyCode::Char(c) => {
                self.search_input.push(c);
                self.apply_search_text(self.search_input.clone());
            }
            _ => {}
        }
    }

    fn apply_search_text(&mut self, query: String) {
        match self.view {
            ActiveView::Sessions => {
                self.session_query = query;
                self.session_selected = 0;
                self.session_offset = 0;
            }
            ActiveView::Data => {
                self.data_query = query;
                self.data_selected = 0;
                self.data_offset = 0;
            }
        }
    }

    fn handle_overlay_key(&mut self, key: KeyEvent) {
        let Some(overlay) = self.overlay.clone() else {
            return;
        };

        match overlay {
            Overlay::ConfirmDeleteOfficial {
                targets,
                skipped_unsupported,
                ..
            } => match key.code {
                KeyCode::Char('y' | 'Y') => {
                    self.overlay = None;
                    self.execute_deletes(&targets, skipped_unsupported);
                }
                KeyCode::Char('a' | 'A') => {
                    self.delete_confirm_all = true;
                    self.overlay = None;
                    self.execute_deletes(&targets, skipped_unsupported);
                }
                _ => {
                    self.overlay = None;
                    self.status_message = Some("已取消删除".to_string());
                }
            },
            Overlay::ConfirmDeleteLocal {
                official_targets,
                local_targets,
                skipped_unsupported,
                ..
            } => match key.code {
                KeyCode::Char('y' | 'Y') => {
                    self.overlay = None;
                    let mut all = official_targets;
                    all.extend(local_targets);
                    self.execute_deletes(&all, skipped_unsupported);
                }
                KeyCode::Char('a' | 'A') => {
                    // Local deletion intentionally ignores A (yes-to-all) until explicit y/Y or cancel.
                    self.status_message =
                        Some("本地删除不支持 A（全部是），请按 y 确认或 n/Esc 取消".to_string());
                }
                KeyCode::Char('n' | 'N' | 'q') | KeyCode::Esc => {
                    self.overlay = None;
                    self.status_message = Some("已取消删除".to_string());
                }
                _ => {}
            },
            Overlay::ConfirmPurge {
                provider_idx,
                target_path,
                ..
            } => match key.code {
                KeyCode::Char('y' | 'Y') => {
                    self.overlay = None;
                    self.execute_purge(provider_idx, &target_path);
                }
                KeyCode::Char('a' | 'A') => {
                    self.status_message =
                        Some("项目清理不支持 A（全部是），请按 y 确认或 n/Esc 取消".to_string());
                }
                KeyCode::Char('n' | 'N' | 'q') | KeyCode::Esc => {
                    self.overlay = None;
                    self.status_message = Some("已取消项目清理".to_string());
                }
                _ => {}
            },
            Overlay::SessionDetail(_)
            | Overlay::DataDetail(_)
            | Overlay::Help
            | Overlay::DataAdvice { .. } => {
                if matches!(
                    key.code,
                    KeyCode::Esc
                        | KeyCode::Enter
                        | KeyCode::Left
                        | KeyCode::Char('q' | 'h' | 'H' | '?')
                ) {
                    self.overlay = None;
                }
            }
        }
    }

    fn handle_sessions_key(&mut self, key: KeyEvent) {
        let visible = self.visible_sessions();
        let count = visible.len();

        match key.code {
            KeyCode::Down | KeyCode::Char('j' | 'J') => {
                if count > 0 && self.session_selected + 1 < count {
                    self.session_selected += 1;
                }
            }
            KeyCode::Up | KeyCode::Char('k' | 'K') => {
                self.session_selected = self.session_selected.saturating_sub(1);
            }
            KeyCode::PageDown => {
                if count > 0 {
                    self.session_selected = (self.session_selected + 10).min(count - 1);
                }
            }
            KeyCode::PageUp => {
                self.session_selected = self.session_selected.saturating_sub(10);
            }
            KeyCode::Home | KeyCode::Char('g') => {
                self.session_selected = 0;
            }
            KeyCode::End | KeyCode::Char('G') => {
                if count > 0 {
                    self.session_selected = count - 1;
                }
            }
            KeyCode::Char('s') => {
                self.cycle_source_filter();
            }
            KeyCode::Char('1') => self.session_sort = SortKey::Status,
            KeyCode::Char('2') => self.session_sort = SortKey::Size,
            KeyCode::Char('3') => self.session_sort = SortKey::Updated,
            KeyCode::Char('4') => self.session_sort = SortKey::Title,
            KeyCode::Char('5') => self.session_sort = SortKey::Cwd,
            KeyCode::Char('6') => self.session_sort = SortKey::Source,
            KeyCode::Char('<' | ',') => {
                let idx = SESSION_SORT_ORDER
                    .iter()
                    .position(|&k| k == self.session_sort)
                    .unwrap_or(0);
                let prev = (idx + SESSION_SORT_ORDER.len() - 1) % SESSION_SORT_ORDER.len();
                self.session_sort = SESSION_SORT_ORDER[prev];
            }
            KeyCode::Char('>' | '.') => {
                let idx = SESSION_SORT_ORDER
                    .iter()
                    .position(|&k| k == self.session_sort)
                    .unwrap_or(0);
                let next = (idx + 1) % SESSION_SORT_ORDER.len();
                self.session_sort = SESSION_SORT_ORDER[next];
            }
            KeyCode::Char('o') => {
                self.session_desc = !self.session_desc;
            }
            KeyCode::Char(' ') => {
                if let Some(session) = visible.get(self.session_selected) {
                    let key = session.key();
                    if !self.marked.remove(&key) {
                        self.marked.insert(key);
                    }
                }
            }
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l' | 'L') => {
                if let Some(session) = visible.get(self.session_selected) {
                    self.overlay = Some(Overlay::SessionDetail(session.clone()));
                }
            }
            KeyCode::Char('a') => {
                self.trigger_archive(&visible);
            }
            KeyCode::Char('d') => {
                self.trigger_delete(&visible);
            }
            KeyCode::Char('r') => {
                if let Some(session) = visible.get(self.session_selected) {
                    match self.build_resume_request(session) {
                        Ok(req) => self.pending_resume = Some(req),
                        Err(err) => self.status_message = Some(format!("无法恢复会话：{err}")),
                    }
                }
            }
            _ => {}
        }
    }

    fn cycle_source_filter(&mut self) {
        if self.providers.len() <= 1 {
            self.status_message = Some("当前仅启用单一来源，无需切换筛选".to_string());
            return;
        }
        let kinds: Vec<ProviderKind> = self.providers.iter().map(|p| p.kind()).collect();
        self.source_filter = match self.source_filter {
            None => kinds.first().copied(),
            Some(curr) => {
                let pos = kinds.iter().position(|&k| k == curr);
                match pos {
                    Some(i) if i + 1 < kinds.len() => Some(kinds[i + 1]),
                    _ => None,
                }
            }
        };
        self.session_selected = 0;
        self.session_offset = 0;
    }

    fn action_targets(&self, visible: &[Session]) -> Vec<Session> {
        if !self.marked.is_empty() {
            self.sessions
                .iter()
                .filter(|s| self.marked.contains(&s.key()))
                .cloned()
                .collect()
        } else if let Some(session) = visible.get(self.session_selected) {
            vec![session.clone()]
        } else {
            Vec::new()
        }
    }

    fn trigger_archive(&mut self, visible: &[Session]) {
        let targets = self.action_targets(visible);
        if targets.is_empty() {
            return;
        }

        let mut supported = Vec::new();
        let mut skipped = 0usize;
        for session in targets {
            let can_archive = self
                .provider_for(session.source)
                .is_some_and(|p| p.capabilities().can_archive);
            if can_archive {
                supported.push(session);
            } else {
                skipped += 1;
            }
        }

        if supported.is_empty() {
            self.status_message = Some(format!("选中的 {skipped} 个会话不支持归档/恢复"));
            return;
        }

        let mut ok_count = 0usize;
        let mut fail_count = 0usize;
        let mut last_err = String::new();

        for session in supported {
            let res = self
                .provider_for(session.source)
                .map(|p| p.toggle_archive(&session));
            match res {
                Some(r) if r.ok => {
                    ok_count += 1;
                    let key = session.key();
                    self.marked.remove(&key);
                    if let Some(item) = self.sessions.iter_mut().find(|s| s.key() == key) {
                        item.state = if item.state == "archived" {
                            "active".to_string()
                        } else {
                            "archived".to_string()
                        };
                        if item.source == ProviderKind::Codex {
                            item.path = None;
                            item.size_bytes = None;
                            item.size_error =
                                Some("归档状态已变更，文件路径待刷新".to_string());
                        }
                    }
                }
                Some(r) => {
                    fail_count += 1;
                    last_err = r.detail;
                }
                None => {
                    fail_count += 1;
                }
            }
        }

        if ok_count > 0 {
            self.data_advice_cache.clear();
        }
        let mut parts = vec![format!("已归档/恢复 {ok_count} 个会话")];
        if fail_count > 0 {
            parts.push(format!("失败 {fail_count} 个（{last_err}）"));
        }
        if skipped > 0 {
            parts.push(format!("已跳过不支持归档的 {skipped} 个会话"));
        }
        self.status_message = Some(parts.join("；"));
    }

    fn trigger_delete(&mut self, visible: &[Session]) {
        let targets = self.action_targets(visible);
        if targets.is_empty() {
            return;
        }

        let mut official = Vec::new();
        let mut local = Vec::new();
        let mut unsupported = 0usize;

        for session in targets {
            if let Some(provider) = self.provider_for(session.source) {
                let caps = provider.capabilities();
                if caps.can_delete_official {
                    official.push(session);
                } else if caps.can_delete_local && self.allow_local_delete {
                    local.push(session);
                } else {
                    unsupported += 1;
                }
            } else {
                unsupported += 1;
            }
        }

        if official.is_empty() && local.is_empty() {
            self.status_message = Some(format!(
                "选中的 {unsupported} 个会话不支持删除（无官方删除接口；如需本地删除请加 --allow-local-delete）"
            ));
            return;
        }

        if local.is_empty() {
            if self.delete_confirm_all {
                self.execute_deletes(&official, unsupported);
            } else {
                let size_summary = session_size_summary(&official);
                self.overlay = Some(Overlay::ConfirmDeleteOfficial {
                    targets: official,
                    skipped_unsupported: unsupported,
                    size_summary,
                });
            }
        } else {
            // Any local-delete target MUST ignore prior delete_confirm_all and require explicit y/Y.
            let mut combined = official.clone();
            combined.extend(local.iter().cloned());
            let size_summary = session_size_summary(&combined);
            self.overlay = Some(Overlay::ConfirmDeleteLocal {
                official_targets: official,
                local_targets: local,
                skipped_unsupported: unsupported,
                size_summary,
            });
        }
    }

    fn execute_deletes(&mut self, targets: &[Session], skipped_unsupported: usize) {
        let mut deleted_keys: HashSet<(ProviderKind, String)> = HashSet::new();
        let mut fail_count = 0usize;
        let mut last_err = String::new();

        for session in targets {
            let res = self
                .provider_for(session.source)
                .map(|p| p.delete_session(session, self.allow_local_delete));
            match res {
                Some(r) if r.ok => {
                    deleted_keys.insert(session.key());
                }
                Some(r) => {
                    fail_count += 1;
                    last_err = r.detail;
                }
                None => {
                    fail_count += 1;
                }
            }
        }

        let deleted_count = deleted_keys.len();
        if !deleted_keys.is_empty() {
            self.sessions.retain(|s| !deleted_keys.contains(&s.key()));
            self.marked.retain(|k| !deleted_keys.contains(k));
            self.data_advice_cache.clear();
        }

        let new_visible_count = self.visible_sessions().len();
        self.clamp_session_selection(new_visible_count);

        let mut parts = vec![format!("已删除 {deleted_count} 个会话")];
        if fail_count > 0 {
            parts.push(format!("失败 {fail_count} 个（{last_err}）"));
        }
        if skipped_unsupported > 0 {
            parts.push(format!("已跳过不支持删除的 {skipped_unsupported} 个会话"));
        }
        self.status_message = Some(parts.join("；"));
    }

    fn handle_data_key(&mut self, key: KeyEvent) {
        let is_virtual = self.data_provider_idx.is_none();
        let count = if is_virtual {
            self.visible_virtual_roots().len()
        } else {
            self.visible_data_entries().len()
        };

        match key.code {
            KeyCode::Down | KeyCode::Char('j' | 'J') => {
                if count > 0 && self.data_selected + 1 < count {
                    self.data_selected += 1;
                }
            }
            KeyCode::Up | KeyCode::Char('k' | 'K') => {
                self.data_selected = self.data_selected.saturating_sub(1);
            }
            KeyCode::PageDown => {
                if count > 0 {
                    self.data_selected = (self.data_selected + 10).min(count - 1);
                }
            }
            KeyCode::PageUp => {
                self.data_selected = self.data_selected.saturating_sub(10);
            }
            KeyCode::Home | KeyCode::Char('g') => {
                self.data_selected = 0;
            }
            KeyCode::End | KeyCode::Char('G') => {
                if count > 0 {
                    self.data_selected = count - 1;
                }
            }
            KeyCode::Char('1') => self.data_sort = DataSortKey::Name,
            KeyCode::Char('2') => self.data_sort = DataSortKey::Size,
            KeyCode::Char('3') => self.data_sort = DataSortKey::Updated,
            KeyCode::Char('4') => self.data_sort = DataSortKey::Action,
            KeyCode::Char('<' | ',') => {
                let idx = DATA_SORT_ORDER
                    .iter()
                    .position(|&k| k == self.data_sort)
                    .unwrap_or(0);
                let prev = (idx + DATA_SORT_ORDER.len() - 1) % DATA_SORT_ORDER.len();
                self.data_sort = DATA_SORT_ORDER[prev];
            }
            KeyCode::Char('>' | '.') => {
                let idx = DATA_SORT_ORDER
                    .iter()
                    .position(|&k| k == self.data_sort)
                    .unwrap_or(0);
                let next = (idx + 1) % DATA_SORT_ORDER.len();
                self.data_sort = DATA_SORT_ORDER[next];
            }
            KeyCode::Char('o') => {
                self.data_desc = !self.data_desc;
            }
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l' | 'L') => {
                if is_virtual {
                    let roots = self.visible_virtual_roots();
                    if let Some(root) = roots.get(self.data_selected) {
                        self.data_provider_idx = Some(root.provider_idx);
                        self.data_dir = Some(root.root.clone());
                        self.data_query.clear();
                        self.data_selected = 0;
                        self.data_offset = 0;
                        self.refresh_data_view();
                    }
                } else {
                    let entries = self.visible_data_entries();
                    if let Some(entry) = entries.get(self.data_selected) {
                        if entry.kind == "目录" {
                            self.data_dir = Some(entry.path.clone());
                            self.data_query.clear();
                            self.data_selected = 0;
                            self.data_offset = 0;
                            self.refresh_data_view();
                        } else {
                            self.overlay = Some(Overlay::DataDetail(entry.clone()));
                        }
                    }
                }
            }
            KeyCode::Left | KeyCode::Backspace | KeyCode::Char('h' | 'H') => {
                self.navigate_data_parent();
            }
            KeyCode::Char('i') => {
                if is_virtual {
                    let roots = self.visible_virtual_roots();
                    if let Some(root) = roots.get(self.data_selected) {
                        self.status_message = Some(format!(
                            "{} 根目录：{}（{}，{}）",
                            root.label,
                            shorten_home(&root.root.to_string_lossy()),
                            human_size(Some(root.size_bytes)),
                            root.status
                        ));
                    }
                } else {
                    let entries = self.visible_data_entries();
                    if let Some(entry) = entries.get(self.data_selected) {
                        self.overlay = Some(Overlay::DataDetail(entry.clone()));
                    }
                }
            }
            KeyCode::Char('R') => {
                if let Some(idx) = self.data_provider_idx {
                    if let Some(provider) = self.providers.get(idx) {
                        let root = provider.root_dir();
                        let at_root = self
                            .data_dir
                            .as_deref()
                            .is_none_or(|dir| dir == root.as_path());
                        let lines = if at_root {
                            let advice = provider.data_advice(&self.data_entries);
                            self.data_advice_cache.insert(idx, advice.clone());
                            advice
                        } else if let Some(cached) = self.data_advice_cache.get(&idx) {
                            cached.clone()
                        } else {
                            let advice = match provider.list_data_entries(&root) {
                                Ok(entries) => provider.data_advice(&entries),
                                Err(_) => provider.data_advice(&[]),
                            };
                            self.data_advice_cache.insert(idx, advice.clone());
                            advice
                        };
                        self.overlay = Some(Overlay::DataAdvice {
                            title: format!("{} 数据目录建议", provider.label()),
                            lines,
                        });
                    }
                } else {
                    self.status_message =
                        Some("请先按 Enter 进入某个工具的数据根目录，再按 R 查看建议".to_string());
                }
            }
            KeyCode::Char('d') => {
                if !is_virtual {
                    self.trigger_data_action();
                } else {
                    self.status_message =
                        Some("根目录只读；请按 Enter 进入目录后操作".to_string());
                }
            }
            _ => {}
        }
    }

    fn navigate_data_parent(&mut self) {
        let Some(idx) = self.data_provider_idx else {
            return;
        };
        let Some(provider) = self.providers.get(idx) else {
            return;
        };
        let root = provider.root_dir();
        let current = self.data_dir.clone().unwrap_or_else(|| root.clone());

        if current == root {
            if self.providers.len() > 1 {
                self.data_provider_idx = None;
                self.data_dir = None;
                self.data_query.clear();
                self.data_selected = 0;
                self.data_offset = 0;
                self.refresh_data_view();
                if let Some(pos) = self
                    .visible_virtual_roots()
                    .iter()
                    .position(|r| r.provider_idx == idx)
                {
                    self.data_selected = pos;
                }
            }
            return;
        }

        let parent = current
            .parent()
            .filter(|p| p.starts_with(&root))
            .map(Path::to_path_buf)
            .unwrap_or(root);
        let prev_dir = current;
        self.data_dir = Some(parent);
        self.data_query.clear();
        self.data_selected = 0;
        self.data_offset = 0;
        self.refresh_data_view();

        if let Some(pos) = self
            .visible_data_entries()
            .iter()
            .position(|e| e.path == prev_dir)
        {
            self.data_selected = pos;
        }
    }

    fn trigger_data_action(&mut self) {
        let Some(idx) = self.data_provider_idx else {
            return;
        };
        let entries = self.visible_data_entries();
        let Some(entry) = entries.get(self.data_selected).cloned() else {
            return;
        };

        if entry.action == "会话" {
            self.view = ActiveView::Sessions;
            self.source_filter = Some(entry.source);
            self.session_sort = SortKey::Size;
            self.session_desc = true;
            self.session_selected = 0;
            self.session_offset = 0;
            self.status_message = Some(format!(
                "已跳转至 {} 会话视图（按大小倒序）",
                entry.source.label()
            ));
            return;
        }

        if entry.action == "清理"
            && let Some(target) = entry.purge_target.clone()
        {
            let Some(provider) = self.providers.get(idx) else {
                return;
            };
            let dry_run = provider.purge_project(&target, true);
            if !dry_run.ok {
                self.status_message = Some(format!("预览清理失败：{}", dry_run.detail));
                return;
            }
            self.overlay = Some(Overlay::ConfirmPurge {
                provider_idx: idx,
                target_path: target,
                preview: dry_run.detail,
            });
            return;
        }

        self.status_message = Some(format!("只读项，不支持直接删除：{}", entry.impact));
    }

    fn execute_purge(&mut self, provider_idx: usize, target_path: &str) {
        let Some(provider) = self.providers.get(provider_idx) else {
            return;
        };
        let res = provider.purge_project(target_path, false);
        if !res.ok {
            self.status_message = Some(format!("项目清理失败：{}", res.detail));
            return;
        }

        let target_canon = canonical_directory(Path::new(target_path));
        let mut pruned_keys: HashSet<(ProviderKind, String)> = HashSet::new();
        for session in &self.sessions {
            if session.source == ProviderKind::Claude
                && !session.cwd.is_empty()
                && canonical_directory(Path::new(&session.cwd)) == target_canon
            {
                pruned_keys.insert(session.key());
            }
        }

        let pruned_count = pruned_keys.len();
        if !pruned_keys.is_empty() {
            self.sessions.retain(|s| !pruned_keys.contains(&s.key()));
            self.marked.retain(|k| !pruned_keys.contains(k));
        }
        let visible_sessions_len = self.visible_sessions().len();
        self.clamp_session_selection(visible_sessions_len);

        self.data_advice_cache.remove(&provider_idx);
        self.refresh_data_view();
        self.status_message = Some(format!(
            "已清理项目 {}（移除 {pruned_count} 条内存会话）：{}",
            shorten_home(target_path),
            res.detail
        ));
    }

    /// Render the complete TUI frame using `ratatui`.
    pub fn render(&mut self, frame: &mut Frame<'_>) {
        let area = frame.area();
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1), // Top nav bar
                Constraint::Length(1), // Context bar
                Constraint::Length(1), // Table header
                Constraint::Min(1),    // Table body
                Constraint::Length(1), // Status / search / key hints
            ])
            .split(area);

        self.render_top_bar(frame, chunks[0]);
        self.render_context_bar(frame, chunks[1]);
        match self.view {
            ActiveView::Sessions => self.render_sessions_table(frame, chunks[2], chunks[3]),
            ActiveView::Data => self.render_data_table(frame, chunks[2], chunks[3]),
        }
        self.render_bottom_bar(frame, chunks[4]);

        if let Some(overlay) = self.overlay.clone() {
            self.render_overlay(frame, area, &overlay);
        }
    }

    fn render_top_bar(&self, frame: &mut Frame<'_>, area: Rect) {
        let active_style = Style::default()
            .fg(Color::Black)
            .bg(Color::Cyan)
            .add_modifier(Modifier::BOLD);
        let inactive_style = Style::default().fg(Color::Gray);

        let mut spans = vec![
            Span::styled(
                " codu ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("│ ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                "[会话]",
                if self.view == ActiveView::Sessions {
                    active_style
                } else {
                    inactive_style
                },
            ),
            Span::raw(" "),
            Span::styled(
                "[数据]",
                if self.view == ActiveView::Data {
                    active_style
                } else {
                    inactive_style
                },
            ),
        ];

        if self.allow_local_delete {
            let badge = "[允许本地删除]";
            let left_w: usize = spans.iter().map(|s| crate::fs_util::display_width(&s.content)).sum();
            let badge_w = crate::fs_util::display_width(badge);
            let pad = (area.width as usize).saturating_sub(left_w + badge_w + 1);
            spans.push(Span::raw(" ".repeat(pad)));
            spans.push(Span::styled(
                badge,
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::LightRed)
                    .add_modifier(Modifier::BOLD),
            ));
        }

        let bar = Paragraph::new(Line::from(spans))
            .style(Style::default().bg(Color::Rgb(24, 28, 36)));
        frame.render_widget(bar, area);
    }

    fn render_context_bar(&self, frame: &mut Frame<'_>, area: Rect) {
        let width = area.width as usize;
        let (left, right) = match self.view {
            ActiveView::Sessions => {
                let mut counts: HashMap<ProviderKind, usize> = HashMap::new();
                for s in &self.sessions {
                    *counts.entry(s.source).or_insert(0) += 1;
                }
                let mut count_parts = Vec::new();
                for p in &self.providers {
                    let c = counts.get(&p.kind()).copied().unwrap_or(0);
                    count_parts.push(format!("{}:{c}", p.kind().as_str()));
                }
                let mut left_parts = vec![count_parts.join(" ")];
                if let Some(src) = self.source_filter {
                    left_parts.push(format!("源:{}", src.as_str()));
                }
                if !self.session_query.is_empty() {
                    left_parts.push(format!("搜索:{}", self.session_query));
                }
                if !self.marked.is_empty() {
                    left_parts.push(format!("已选:{}", self.marked.len()));
                }
                let visible = self.visible_sessions();
                let arrow = if self.session_desc { "↓" } else { "↑" };
                let right = format!(
                    "{} │ 排序:{}{arrow}",
                    session_size_summary(&visible),
                    self.session_sort.as_str()
                );
                (left_parts.join(" │ "), right)
            }
            ActiveView::Data => {
                let path_label = if let Some(idx) = self.data_provider_idx {
                    let provider = &self.providers[idx];
                    let dir = self
                        .data_dir
                        .as_deref()
                        .map(|p| shorten_home(&p.to_string_lossy()))
                        .unwrap_or_else(|| shorten_home(&provider.root_dir().to_string_lossy()));
                    format!("{}: {dir}", provider.label())
                } else {
                    "多工具数据根目录".to_string()
                };
                let mut left_parts = vec![path_label];
                if !self.data_query.is_empty() {
                    left_parts.push(format!("搜索:{}", self.data_query));
                }
                let total_bytes: u64 = if self.data_provider_idx.is_none() {
                    self.visible_virtual_roots()
                        .iter()
                        .map(|r| r.size_bytes)
                        .sum()
                } else {
                    self.visible_data_entries()
                        .iter()
                        .map(|e| e.size_bytes)
                        .sum()
                };
                let arrow = if self.data_desc { "↓" } else { "↑" };
                let right = format!(
                    "{} │ 排序:{}{arrow}",
                    human_size(Some(total_bytes)),
                    self.data_sort.as_str()
                );
                (left_parts.join(" │ "), right)
            }
        };

        let right_w = crate::fs_util::display_width(&right);
        let left_w = width.saturating_sub(right_w + 2);
        let line = format!(" {} {}", fit_text(&left, left_w), right);
        let bar = Paragraph::new(line).style(Style::default().fg(Color::Yellow));
        frame.render_widget(bar, area);
    }

    fn render_sessions_table(&mut self, frame: &mut Frame<'_>, header_area: Rect, body_area: Rect) {
        let width = header_area.width as usize;
        let (title_w, cwd_w) = session_column_widths(width);
        let arrow = if self.session_desc { "↓" } else { "↑" };
        let col_label = |key: SortKey, name: &str| -> String {
            if self.session_sort == key {
                format!("{name}{arrow}")
            } else {
                name.to_string()
            }
        };

        let mut header = format!(
            "  {} {} {:>7} {}  {}",
            fit_text(&col_label(SortKey::Source, "SRC"), 6),
            fit_text(&col_label(SortKey::Status, "STATE"), 8),
            col_label(SortKey::Size, "SIZE"),
            fit_text(&col_label(SortKey::Updated, "UPDATED"), 16),
            fit_text(&col_label(SortKey::Title, "NAME / INTRO"), title_w),
        );
        if cwd_w > 0 {
            header.push_str("  ");
            header.push_str(&fit_text(&col_label(SortKey::Cwd, "CWD"), cwd_w));
        }

        frame.render_widget(
            Paragraph::new(header).style(
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
            ),
            header_area,
        );

        let visible = self.visible_sessions();
        let rows_height = body_area.height as usize;
        if visible.is_empty() {
            let empty = Paragraph::new(" （没有匹配的会话）").style(Style::default().fg(Color::DarkGray));
            frame.render_widget(empty, body_area);
            return;
        }

        self.clamp_session_selection(visible.len());
        if rows_height > 0 {
            if self.session_selected < self.session_offset {
                self.session_offset = self.session_selected;
            } else if self.session_selected >= self.session_offset + rows_height {
                self.session_offset = self.session_selected + 1 - rows_height;
            }
        }

        let mut lines = Vec::with_capacity(rows_height);
        for (i, session) in visible
            .iter()
            .enumerate()
            .skip(self.session_offset)
            .take(rows_height)
        {
            let marker = if self.marked.contains(&session.key()) {
                "* "
            } else {
                "  "
            };
            let updated = session
                .updated
                .with_timezone(&Local)
                .format("%Y-%m-%d %H:%M")
                .to_string();
            let mut row = format!(
                "{marker}{} {} {:>7} {}  {}",
                fit_text(session.source.as_str(), 6),
                fit_text(&session.state, 8),
                human_size(session.size_bytes),
                fit_text(&updated, 16),
                fit_text(&session.title, title_w),
            );
            if cwd_w > 0 {
                row.push_str("  ");
                row.push_str(&fit_text_end(&shorten_home(&session.cwd), cwd_w));
            }

            let style = if i == self.session_selected {
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::White)
                    .add_modifier(Modifier::BOLD)
            } else if self.marked.contains(&session.key()) {
                Style::default().fg(Color::LightYellow)
            } else {
                Style::default()
            };
            lines.push(Line::from(Span::styled(row, style)));
        }

        frame.render_widget(Paragraph::new(lines), body_area);
    }

    fn render_data_table(&mut self, frame: &mut Frame<'_>, header_area: Rect, body_area: Rect) {
        let width = header_area.width as usize;
        let fixed_w = 2 + 8 + 1 + 16 + 2 + 10; // marker + size + gap + updated + gap + action
        let name_w = width.saturating_sub(fixed_w + 2).max(12);
        let arrow = if self.data_desc { "↓" } else { "↑" };
        let col_label = |key: DataSortKey, name: &str| -> String {
            if self.data_sort == key {
                format!("{name}{arrow}")
            } else {
                name.to_string()
            }
        };

        let header_action_name = if self.data_provider_idx.is_none() {
            "STATUS"
        } else {
            "ACTION"
        };
        let header = format!(
            "  {} {:>8} {}  {}",
            fit_text(&col_label(DataSortKey::Name, "NAME"), name_w),
            col_label(DataSortKey::Size, "SIZE"),
            fit_text(&col_label(DataSortKey::Updated, "UPDATED"), 16),
            fit_text(&col_label(DataSortKey::Action, header_action_name), 10),
        );
        frame.render_widget(
            Paragraph::new(header).style(
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
            ),
            header_area,
        );

        let rows_height = body_area.height as usize;

        if self.data_provider_idx.is_none() {
            let roots = self.visible_virtual_roots();
            if roots.is_empty() {
                frame.render_widget(
                    Paragraph::new(" （没有匹配的数据根目录）")
                        .style(Style::default().fg(Color::DarkGray)),
                    body_area,
                );
                return;
            }
            self.clamp_data_selection(roots.len());
            if rows_height > 0 {
                if self.data_selected < self.data_offset {
                    self.data_offset = self.data_selected;
                } else if self.data_selected >= self.data_offset + rows_height {
                    self.data_offset = self.data_selected + 1 - rows_height;
                }
            }
            let mut lines = Vec::with_capacity(rows_height);
            for (i, root) in roots
                .iter()
                .enumerate()
                .skip(self.data_offset)
                .take(rows_height)
            {
                let label = format!(
                    "{} ({})",
                    root.label,
                    shorten_home(&root.root.to_string_lossy())
                );
                let updated = root
                    .updated
                    .with_timezone(&Local)
                    .format("%Y-%m-%d %H:%M")
                    .to_string();
                let size_str = if root.complete {
                    human_size(Some(root.size_bytes))
                } else {
                    format!("{}?", human_size(Some(root.size_bytes)))
                };
                let row = format!(
                    "  {} {:>8} {}  {}",
                    fit_text(&label, name_w),
                    size_str,
                    fit_text(&updated, 16),
                    fit_text(root.status, 10),
                );
                let style = if i == self.data_selected {
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::White)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                lines.push(Line::from(Span::styled(row, style)));
            }
            frame.render_widget(Paragraph::new(lines), body_area);
            return;
        }

        let entries = self.visible_data_entries();
        if entries.is_empty() {
            frame.render_widget(
                Paragraph::new(" （目录为空或无匹配项）").style(Style::default().fg(Color::DarkGray)),
                body_area,
            );
            return;
        }
        self.clamp_data_selection(entries.len());
        if rows_height > 0 {
            if self.data_selected < self.data_offset {
                self.data_offset = self.data_selected;
            } else if self.data_selected >= self.data_offset + rows_height {
                self.data_offset = self.data_selected + 1 - rows_height;
            }
        }
        let mut lines = Vec::with_capacity(rows_height);
        for (i, entry) in entries
            .iter()
            .enumerate()
            .skip(self.data_offset)
            .take(rows_height)
        {
            let mut name = entry
                .path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| entry.path.to_string_lossy().into_owned());
            if entry.kind == "目录" {
                name.push('/');
            } else if entry.kind == "链接" {
                name.push('@');
            }
            let updated = entry
                .updated
                .with_timezone(&Local)
                .format("%Y-%m-%d %H:%M")
                .to_string();
            let size_str = if entry.complete {
                human_size(Some(entry.size_bytes))
            } else {
                format!("{}?", human_size(Some(entry.size_bytes)))
            };
            let row = format!(
                "  {} {:>8} {}  {}",
                fit_text(&name, name_w),
                size_str,
                fit_text(&updated, 16),
                fit_text(&entry.action, 10),
            );
            let style = if i == self.data_selected {
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::White)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            lines.push(Line::from(Span::styled(row, style)));
        }
        frame.render_widget(Paragraph::new(lines), body_area);
    }

    fn render_bottom_bar(&self, frame: &mut Frame<'_>, area: Rect) {
        let (text, style) = if self.search_active {
            (
                format!(" /{}█  [Enter 确认  Esc 取消/清除]", self.search_input),
                Style::default().fg(Color::Black).bg(Color::Yellow),
            )
        } else if let Some(msg) = &self.status_message {
            (
                format!(" {msg}"),
                Style::default().fg(Color::LightCyan).bg(Color::Rgb(24, 28, 36)),
            )
        } else {
            let hint = match self.view {
                ActiveView::Sessions => {
                    " j/k 移动  Space 标记  s 筛选源  1-6/o 排序  / 搜索  a 归档  d 删除  r 恢复  Tab 数据  ? 帮助  q 退出"
                }
                ActiveView::Data => {
                    " j/k 移动  Enter/l 进入  h/← 返回  1-4/o 排序  / 搜索  i 详情  R 建议  d 操作  Tab 会话  ? 帮助  q 退出"
                }
            };
            (
                hint.to_string(),
                Style::default().fg(Color::Gray).bg(Color::Rgb(24, 28, 36)),
            )
        };

        frame.render_widget(Paragraph::new(text).style(style), area);
    }

    fn render_overlay(&self, frame: &mut Frame<'_>, area: Rect, overlay: &Overlay) {
        let modal_area = centered_rect(80, 70, area);
        frame.render_widget(Clear, modal_area);

        let (title, lines, border_color) = match overlay {
            Overlay::SessionDetail(s) => {
                let mut rows = vec![
                    format!("来源: {}", s.source.label()),
                    format!("会话 ID: {}", s.session_id),
                    format!("状态: {} ({})", s.state, s.status),
                    format!(
                        "更新时间: {}",
                        s.updated.with_timezone(&Local).format("%Y-%m-%d %H:%M:%S")
                    ),
                    format!("大小: {}", human_size(s.size_bytes)),
                    format!("工作目录: {}", shorten_home(&s.cwd)),
                    format!(
                        "本地路径: {}",
                        s.path
                            .as_deref()
                            .map(|p| shorten_home(&p.to_string_lossy()))
                            .unwrap_or_else(|| "无".to_string())
                    ),
                    format!("名称/简介: {}", s.title),
                ];
                if let Some(err) = &s.size_error {
                    rows.push(format!("大小说明: {err}"));
                }
                rows.push(String::new());
                rows.push("按 Esc / q / h 返回".to_string());
                (" 会话详情 ", rows, Color::Cyan)
            }
            Overlay::DataDetail(e) => {
                let mut rows = vec![
                    format!("来源: {}", e.source.label()),
                    format!("路径: {}", shorten_home(&e.path.to_string_lossy())),
                    format!("类型: {}", e.kind),
                    format!(
                        "估算大小: {}{}",
                        human_size(Some(e.size_bytes)),
                        if e.complete { "" } else { "（扫描不完整）" }
                    ),
                    format!("处理方式: {}", e.action),
                    format!("说明: {}", e.description),
                    format!("删除影响: {}", e.impact),
                    format!("判断依据: {}", e.basis),
                ];
                if let Some(target) = &e.purge_target {
                    rows.push(format!("可清理项目路径: {}", shorten_home(target)));
                }
                rows.push(String::new());
                rows.push("按 Esc / q / h 返回".to_string());
                (" 数据项详情 ", rows, Color::Cyan)
            }
            Overlay::Help => (
                " 快捷键帮助 ",
                vec![
                    "Tab          切换会话 / 数据视图".to_string(),
                    "j/k, ↑/↓     上下移动；PgUp/PgDn 翻页；g/G 首尾".to_string(),
                    "s            循环筛选来源（全部 / Codex / AGY / Claude）".to_string(),
                    "1-6 / 1-4    选择排序列；</> 切换列；o 切换升降序".to_string(),
                    "/  Esc       搜索；Esc 取消或清除搜索".to_string(),
                    "Space        标记/取消标记会话（供批量 a/d 操作）".to_string(),
                    "a / d / r    归档恢复 / 删除 / 进入恢复会话".to_string(),
                    "Enter/l, h   进入详情或目录 / 返回上级目录".to_string(),
                    "i / R        数据项详情 / 查看当前工具数据目录建议".to_string(),
                    "q            返回或退出".to_string(),
                ],
                Color::Cyan,
            ),
            Overlay::DataAdvice { title, lines } => {
                let mut rows = lines.clone();
                rows.push(String::new());
                rows.push("按 Esc / q / h 返回".to_string());
                (title.as_str(), rows, Color::Yellow)
            }
            Overlay::ConfirmDeleteOfficial {
                targets,
                skipped_unsupported,
                size_summary,
            } => {
                let mut rows = vec![
                    format!("确认通过官方接口永久删除 {} 个会话？", targets.len()),
                    format!("大小汇总: {size_summary}"),
                ];
                if *skipped_unsupported > 0 {
                    rows.push(format!("已跳过不支持删除的 {skipped_unsupported} 个会话"));
                }
                rows.push(String::new());
                rows.push("[y/N/A=本次运行以后全部是]".to_string());
                (" 确认删除 ", rows, Color::LightRed)
            }
            Overlay::ConfirmDeleteLocal {
                official_targets,
                local_targets,
                skipped_unsupported,
                size_summary,
            } => {
                let mut rows = vec![
                    "⚠ 警告：含本地文件/目录删除，可能遗留外部索引引用！".to_string(),
                    format!(
                        "待删除：官方删除 {} 个，本地删除 {} 个（总大小 {size_summary}）",
                        official_targets.len(),
                        local_targets.len()
                    ),
                ];
                if *skipped_unsupported > 0 {
                    rows.push(format!("已跳过不支持删除的 {skipped_unsupported} 个会话"));
                }
                rows.push(String::new());
                rows.push("确认执行？[y/N]（本地删除不支持 A 全部是）".to_string());
                (" 确认本地删除 ", rows, Color::Red)
            }
            Overlay::ConfirmPurge {
                target_path,
                preview,
                ..
            } => {
                let rows = vec![
                    format!("目标项目: {}", shorten_home(target_path)),
                    "--- dry-run 预览 ---".to_string(),
                    preview.clone(),
                    String::new(),
                    "确认执行 claude purge --yes？[y/N]（不支持 A）".to_string(),
                ];
                (" 确认清理 Claude 项目 ", rows, Color::LightRed)
            }
        };

        let block = Block::default()
            .borders(Borders::ALL)
            .title(title)
            .border_style(Style::default().fg(border_color));
        let paragraph = Paragraph::new(lines.join("\n"))
            .block(block)
            .wrap(Wrap { trim: false });
        frame.render_widget(paragraph, modal_area);
    }
}

fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(area);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vertical[1])[1]
}

fn run_resume_process(req: &ResumeRequest) -> String {
    let mut cmd = Command::new(&req.command[0]);
    cmd.args(&req.command[1..]);
    if let Some(dir) = &req.cwd {
        cmd.current_dir(dir);
    }
    match cmd.status() {
        Ok(status) if status.success() => "已从会话返回".to_string(),
        Ok(status) => format!("会话进程退出，状态码：{status}"),
        Err(err) => format!("启动恢复命令失败：{err}"),
    }
}

/// Run the interactive full-screen TUI event loop.
pub fn run_tui(
    providers: Vec<Box<dyn Provider>>,
    sessions: Vec<Session>,
    allow_local_delete: bool,
) -> io::Result<()> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut app = TuiApp::new(providers, sessions, allow_local_delete);
    let result = (|| -> io::Result<()> {
        loop {
            terminal.draw(|frame| app.render(frame))?;

            if app.should_quit {
                break;
            }

            if event::poll(Duration::from_millis(100))?
                && let Event::Key(key) = event::read()?
            {
                app.handle_key(key);
            }

            if let Some(req) = app.pending_resume.take() {
                disable_raw_mode()?;
                execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
                terminal.show_cursor()?;

                let status_msg = run_resume_process(&req);

                execute!(terminal.backend_mut(), EnterAlternateScreen)?;
                enable_raw_mode()?;
                terminal.clear()?;
                app.status_message = Some(status_msg);
            }
        }
        Ok(())
    })();

    let _ = disable_raw_mode();
    let _ = execute!(terminal.backend_mut(), LeaveAlternateScreen);
    let _ = terminal.show_cursor();

    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{
        ActionResult, DiscoveryResult, ProviderCapabilities, SessionRuntimeState,
    };
    use chrono::TimeZone;
    use std::sync::{Arc, Mutex};
    use tempfile::TempDir;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn make_session(
        source: ProviderKind,
        id: &str,
        secs: i64,
        size: Option<u64>,
        title: &str,
        cwd: &str,
    ) -> Session {
        Session {
            source,
            updated: Utc.timestamp_opt(secs, 0).single().unwrap(),
            state: "active".to_string(),
            status: "idle".to_string(),
            runtime_state: SessionRuntimeState::Idle,
            can_resume: true,
            has_official_delete: false,
            has_local_delete: false,
            is_current_dir: false,
            session_id: id.to_string(),
            size_bytes: size,
            size_error: None,
            title: title.to_string(),
            cwd: cwd.to_string(),
            path: None,
        }
    }

    struct MockProvider {
        kind: ProviderKind,
        label: &'static str,
        caps: ProviderCapabilities,
        root: PathBuf,
        deleted: Arc<Mutex<Vec<String>>>,
        purge_calls: Arc<Mutex<Vec<(String, bool)>>>,
        data_map: HashMap<PathBuf, Vec<DataEntry>>,
    }

    impl MockProvider {
        fn new(kind: ProviderKind, caps: ProviderCapabilities, root: PathBuf) -> Self {
            Self {
                kind,
                label: kind.label(),
                caps,
                root,
                deleted: Arc::new(Mutex::new(Vec::new())),
                purge_calls: Arc::new(Mutex::new(Vec::new())),
                data_map: HashMap::new(),
            }
        }
    }

    impl Provider for MockProvider {
        fn kind(&self) -> ProviderKind {
            self.kind
        }
        fn label(&self) -> &'static str {
            self.label
        }
        fn capabilities(&self) -> ProviderCapabilities {
            self.caps
        }
        fn root_dir(&self) -> PathBuf {
            self.root.clone()
        }
        fn discover_sessions(
            &self,
            _directory: Option<&Path>,
            _progress: &dyn Fn(String),
        ) -> DiscoveryResult {
            DiscoveryResult {
                sessions: Vec::new(),
                fallback_note: None,
            }
        }
        fn delete_session(&self, session: &Session, allow_local_delete: bool) -> ActionResult {
            if !self.caps.can_delete_official && !(self.caps.can_delete_local && allow_local_delete)
            {
                return ActionResult::err("refused");
            }
            self.deleted.lock().unwrap().push(session.session_id.clone());
            ActionResult::ok("deleted")
        }
        fn toggle_archive(&self, _session: &Session) -> ActionResult {
            ActionResult {
                ok: self.caps.can_archive,
                detail: "toggled".to_string(),
                updated_session: None,
            }
        }
        fn resume_command(&self, session: &Session) -> Result<Vec<String>, String> {
            Ok(vec![
                self.kind.as_str().to_string(),
                "resume".to_string(),
                session.session_id.clone(),
            ])
        }
        fn list_data_entries(&self, directory: &Path) -> io::Result<Vec<DataEntry>> {
            Ok(self.data_map.get(directory).cloned().unwrap_or_default())
        }
        fn data_advice(&self, entries: &[DataEntry]) -> Vec<String> {
            let total: u64 = entries.iter().map(|e| e.size_bytes).sum();
            let names: Vec<String> = entries
                .iter()
                .filter_map(|e| e.path.file_name().map(|n| n.to_string_lossy().into_owned()))
                .collect();
            vec![
                format!("total:{total}"),
                format!("entries:{}", names.join(",")),
            ]
        }
        fn purge_project(&self, target_path: &str, dry_run: bool) -> ActionResult {
            self.purge_calls
                .lock()
                .unwrap()
                .push((target_path.to_string(), dry_run));
            ActionResult::ok(if dry_run {
                format!("Would purge {target_path}")
            } else {
                format!("Purged {target_path}")
            })
        }
    }

    fn codex_caps() -> ProviderCapabilities {
        ProviderCapabilities {
            can_archive: true,
            can_delete_official: true,
            can_delete_local: false,
            can_resume: true,
            can_purge_project: false,
        }
    }

    fn agy_caps() -> ProviderCapabilities {
        ProviderCapabilities {
            can_archive: false,
            can_delete_official: false,
            can_delete_local: true,
            can_resume: true,
            can_purge_project: false,
        }
    }

    fn claude_caps() -> ProviderCapabilities {
        ProviderCapabilities {
            can_archive: false,
            can_delete_official: false,
            can_delete_local: true,
            can_resume: true,
            can_purge_project: true,
        }
    }

    #[test]
    fn test_tui_source_filter_cycles_and_sort_keys_1_to_6() {
        let providers: Vec<Box<dyn Provider>> = vec![
            Box::new(MockProvider::new(
                ProviderKind::Codex,
                codex_caps(),
                PathBuf::from("/tmp/codex"),
            )),
            Box::new(MockProvider::new(
                ProviderKind::Agy,
                agy_caps(),
                PathBuf::from("/tmp/agy"),
            )),
            Box::new(MockProvider::new(
                ProviderKind::Claude,
                claude_caps(),
                PathBuf::from("/tmp/claude"),
            )),
        ];
        let sessions = vec![
            make_session(ProviderKind::Codex, "c1", 300, Some(100), "alpha", "/a"),
            make_session(ProviderKind::Agy, "a1", 200, Some(200), "beta", "/b"),
            make_session(ProviderKind::Claude, "cl1", 100, Some(300), "gamma", "/c"),
        ];
        let mut app = TuiApp::new(providers, sessions, false);

        assert_eq!(app.source_filter, None);
        app.handle_key(key(KeyCode::Char('s')));
        assert_eq!(app.source_filter, Some(ProviderKind::Codex));
        app.handle_key(key(KeyCode::Char('s')));
        assert_eq!(app.source_filter, Some(ProviderKind::Agy));
        app.handle_key(key(KeyCode::Char('s')));
        assert_eq!(app.source_filter, Some(ProviderKind::Claude));
        app.handle_key(key(KeyCode::Char('s')));
        assert_eq!(app.source_filter, None);

        let expected = [
            ('1', SortKey::Status),
            ('2', SortKey::Size),
            ('3', SortKey::Updated),
            ('4', SortKey::Title),
            ('5', SortKey::Cwd),
            ('6', SortKey::Source),
        ];
        for (ch, sort_key) in expected {
            app.handle_key(key(KeyCode::Char(ch)));
            assert_eq!(app.session_sort, sort_key);
        }

        // Search and Esc clear
        app.handle_key(key(KeyCode::Char('/')));
        assert!(app.search_active);
        for ch in "beta".chars() {
            app.handle_key(key(KeyCode::Char(ch)));
        }
        app.handle_key(key(KeyCode::Enter));
        assert!(!app.search_active);
        assert_eq!(app.session_query, "beta");
        assert_eq!(app.visible_sessions().len(), 1);

        app.handle_key(key(KeyCode::Esc));
        assert!(app.session_query.is_empty());
        assert_eq!(app.visible_sessions().len(), 3);
    }

    #[test]
    fn test_tui_mixed_delete_without_local_delete_only_deletes_codex() {
        let codex = MockProvider::new(ProviderKind::Codex, codex_caps(), PathBuf::from("/tmp/c"));
        let agy = MockProvider::new(ProviderKind::Agy, agy_caps(), PathBuf::from("/tmp/a"));
        let codex_deleted = Arc::clone(&codex.deleted);
        let agy_deleted = Arc::clone(&agy.deleted);

        let sessions = vec![
            make_session(ProviderKind::Codex, "c1", 200, Some(100), "codex-1", "/a"),
            make_session(ProviderKind::Agy, "a1", 100, Some(200), "agy-1", "/b"),
        ];
        let mut app = TuiApp::new(vec![Box::new(codex), Box::new(agy)], sessions, false);

        // Mark both sessions
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char(' ')));
        assert_eq!(app.marked.len(), 2);

        // Press d -> official confirm with 1 target and 1 skipped
        app.handle_key(key(KeyCode::Char('d')));
        match &app.overlay {
            Some(Overlay::ConfirmDeleteOfficial {
                targets,
                skipped_unsupported,
                ..
            }) => {
                assert_eq!(targets.len(), 1);
                assert_eq!(targets[0].session_id, "c1");
                assert_eq!(*skipped_unsupported, 1);
            }
            other => panic!("expected ConfirmDeleteOfficial, got {other:?}"),
        }

        // Confirm with y -> only codex deleted, agy untouched, status reports skipped
        app.handle_key(key(KeyCode::Char('y')));
        assert_eq!(codex_deleted.lock().unwrap().as_slice(), &["c1"]);
        assert!(agy_deleted.lock().unwrap().is_empty());
        assert_eq!(app.sessions.len(), 1);
        assert_eq!(app.sessions[0].session_id, "a1");
        let msg = app.status_message.as_deref().unwrap_or("");
        assert!(msg.contains("已删除 1 个会话"), "status={msg}");
        assert!(msg.contains("跳过") && msg.contains("1"), "status={msg}");
    }

    #[test]
    fn test_tui_local_delete_ignores_prior_yes_to_all() {
        let codex = MockProvider::new(ProviderKind::Codex, codex_caps(), PathBuf::from("/tmp/c"));
        let agy = MockProvider::new(ProviderKind::Agy, agy_caps(), PathBuf::from("/tmp/a"));
        let codex_deleted = Arc::clone(&codex.deleted);
        let agy_deleted = Arc::clone(&agy.deleted);

        let sessions = vec![
            make_session(ProviderKind::Codex, "c1", 200, Some(100), "codex-1", "/a"),
            make_session(ProviderKind::Agy, "a1", 100, Some(200), "agy-1", "/b"),
        ];
        let mut app = TuiApp::new(vec![Box::new(codex), Box::new(agy)], sessions, true);

        // First delete codex session with 'A' (sets delete_confirm_all = true)
        app.handle_key(key(KeyCode::Char('d')));
        assert!(matches!(app.overlay, Some(Overlay::ConfirmDeleteOfficial { .. })));
        app.handle_key(key(KeyCode::Char('A')));
        assert!(app.delete_confirm_all);
        assert_eq!(codex_deleted.lock().unwrap().as_slice(), &["c1"]);

        // Now press 'd' on the remaining agy session -> MUST open ConfirmDeleteLocal
        app.handle_key(key(KeyCode::Char('d')));
        assert!(matches!(app.overlay, Some(Overlay::ConfirmDeleteLocal { .. })));

        // Pressing 'A' MUST NOT confirm or close modal
        app.handle_key(key(KeyCode::Char('A')));
        assert!(matches!(app.overlay, Some(Overlay::ConfirmDeleteLocal { .. })));
        assert!(agy_deleted.lock().unwrap().is_empty());

        // Pressing explicit 'y' confirms and deletes agy session
        app.handle_key(key(KeyCode::Char('y')));
        assert!(app.overlay.is_none());
        assert_eq!(agy_deleted.lock().unwrap().as_slice(), &["a1"]);
        assert!(app.sessions.is_empty());
    }

    #[test]
    fn test_tui_multi_root_data_view_and_claude_purge_prunes_sessions() {
        let tmp = TempDir::new().unwrap();
        let proj_dir = tmp.path().join("my-project");
        fs::create_dir_all(&proj_dir).unwrap();
        let proj_str = proj_dir.to_string_lossy().into_owned();

        let codex_root = tmp.path().join("codex");
        let claude_root = tmp.path().join("claude");
        let claude_projects = claude_root.join("projects");
        let claude_proj_entry = claude_projects.join("-tmp-my-project");
        fs::create_dir_all(&codex_root).unwrap();
        fs::create_dir_all(&claude_proj_entry).unwrap();

        let codex = MockProvider::new(ProviderKind::Codex, codex_caps(), codex_root);
        let mut claude = MockProvider::new(ProviderKind::Claude, claude_caps(), claude_root.clone());
        let purge_calls = Arc::clone(&claude.purge_calls);

        let now = Utc.timestamp_opt(500, 0).single().unwrap();
        claude.data_map.insert(
            claude_root.clone(),
            vec![DataEntry {
                source: ProviderKind::Claude,
                path: claude_projects.clone(),
                kind: "目录",
                size_bytes: 1024,
                updated: now,
                description: "projects".to_string(),
                impact: "purge".to_string(),
                basis: "dir".to_string(),
                action: "会话".to_string(),
                complete: true,
                purge_target: None,
            }],
        );
        claude.data_map.insert(
            claude_projects.clone(),
            vec![DataEntry {
                source: ProviderKind::Claude,
                path: claude_proj_entry.clone(),
                kind: "目录",
                size_bytes: 1024,
                updated: now,
                description: "proj".to_string(),
                impact: "purge".to_string(),
                basis: "dir".to_string(),
                action: "清理".to_string(),
                complete: true,
                purge_target: Some(proj_str.clone()),
            }],
        );

        let sessions = vec![
            make_session(
                ProviderKind::Claude,
                "cl-match",
                300,
                Some(500),
                "match",
                &proj_str,
            ),
            make_session(
                ProviderKind::Claude,
                "cl-other",
                200,
                Some(500),
                "other",
                "/other/project",
            ),
            make_session(
                ProviderKind::Codex,
                "cx-same-cwd",
                100,
                Some(500),
                "codex",
                &proj_str,
            ),
        ];

        let mut app = TuiApp::new(vec![Box::new(codex), Box::new(claude)], sessions, false);
        app.marked.insert((ProviderKind::Claude, "cl-match".to_string()));
        app.marked.insert((ProviderKind::Claude, "cl-other".to_string()));

        // Tab opens virtual provider-root list
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.view, ActiveView::Data);
        assert_eq!(app.data_provider_idx, None);
        let roots = app.visible_virtual_roots();
        assert_eq!(roots.len(), 2);

        // Select Claude root and Enter
        let claude_pos = roots
            .iter()
            .position(|r| r.source == ProviderKind::Claude)
            .unwrap();
        app.data_selected = claude_pos;
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.data_provider_idx, Some(1));
        assert_eq!(app.data_dir, Some(claude_root));

        // Enter projects/
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.data_dir, Some(claude_projects));

        // Press 'd' on project dir -> runs dry-run preview and opens ConfirmPurge
        app.handle_key(key(KeyCode::Char('d')));
        assert!(matches!(app.overlay, Some(Overlay::ConfirmPurge { .. })));
        assert_eq!(
            purge_calls.lock().unwrap().as_slice(),
            &[(proj_str.clone(), true)]
        );

        // 'A' is ignored in ConfirmPurge
        app.handle_key(key(KeyCode::Char('A')));
        assert!(matches!(app.overlay, Some(Overlay::ConfirmPurge { .. })));

        // Press 'y' -> executes purge (--yes) and prunes matching Claude session from sessions & marked
        app.handle_key(key(KeyCode::Char('y')));
        assert!(app.overlay.is_none());
        assert_eq!(
            purge_calls.lock().unwrap().as_slice(),
            &[(proj_str.clone(), true), (proj_str, false)]
        );

        let remaining_ids: Vec<&str> = app.sessions.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(remaining_ids, vec!["cl-other", "cx-same-cwd"]);
        assert!(!app.marked.contains(&(ProviderKind::Claude, "cl-match".to_string())));
        assert!(app.marked.contains(&(ProviderKind::Claude, "cl-other".to_string())));
    }

    #[test]
    fn test_tui_resume_handles_missing_cwd_gracefully() {
        let existing_dir = TempDir::new().unwrap();
        let existing_str = existing_dir.path().to_string_lossy().into_owned();
        let missing_str = existing_dir
            .path()
            .join("definitely-does-not-exist")
            .to_string_lossy()
            .into_owned();

        let providers: Vec<Box<dyn Provider>> = vec![Box::new(MockProvider::new(
            ProviderKind::Codex,
            codex_caps(),
            PathBuf::from("/tmp/codex"),
        ))];
        let missing_session = make_session(
            ProviderKind::Codex,
            "s-missing",
            200,
            Some(10),
            "missing",
            &missing_str,
        );
        let existing_session = make_session(
            ProviderKind::Codex,
            "s-existing",
            100,
            Some(10),
            "existing",
            &existing_str,
        );

        let app = TuiApp::new(
            providers,
            vec![missing_session.clone(), existing_session.clone()],
            false,
        );

        let req_missing = app
            .build_resume_request(&missing_session)
            .expect("resume request should succeed even when cwd is missing");
        assert_eq!(req_missing.command, vec!["codex", "resume", "s-missing"]);
        assert_eq!(req_missing.cwd, None);

        let req_existing = app
            .build_resume_request(&existing_session)
            .expect("resume request should succeed for existing cwd");
        assert_eq!(req_existing.command, vec!["codex", "resume", "s-existing"]);
        assert_eq!(req_existing.cwd, Some(PathBuf::from(&existing_str)));
    }

    #[test]
    fn test_tui_renders_sessions_badge_and_data_view() {
        use ratatui::backend::TestBackend;

        let providers: Vec<Box<dyn Provider>> = vec![
            Box::new(MockProvider::new(
                ProviderKind::Codex,
                codex_caps(),
                PathBuf::from("/tmp/codex"),
            )),
            Box::new(MockProvider::new(
                ProviderKind::Agy,
                agy_caps(),
                PathBuf::from("/tmp/agy"),
            )),
        ];
        let sessions = vec![make_session(
            ProviderKind::Codex,
            "c1",
            300,
            Some(2048),
            "render-test",
            "/tmp/project",
        )];
        let mut app = TuiApp::new(providers, sessions, true);

        let buffer_text = |buf: &ratatui::buffer::Buffer| -> String {
            let mut out = String::new();
            for y in 0..buf.area.height {
                let mut x = 0;
                while x < buf.area.width {
                    let sym = buf[(x, y)].symbol();
                    out.push_str(sym);
                    x += crate::fs_util::display_width(sym).max(1) as u16;
                }
                out.push('\n');
            }
            out
        };

        let backend = TestBackend::new(100, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();

        let rendered = buffer_text(terminal.backend().buffer());
        assert!(rendered.contains("[允许本地删除]"), "rendered={rendered}");
        assert!(rendered.contains("SRC"));
        assert!(rendered.contains("render-test"));

        app.handle_key(key(KeyCode::Tab));
        terminal.draw(|frame| app.render(frame)).unwrap();
        let data_rendered = buffer_text(terminal.backend().buffer());
        assert!(
            data_rendered.contains("多工具数据根目录"),
            "data_rendered={data_rendered}"
        );
    }

    #[test]
    fn test_tui_data_advice_inside_subdirectory_uses_root_entries() {
        let temp = tempfile::TempDir::new().unwrap();
        let root = temp.path().join("codex");
        let sessions_dir = root.join("sessions");
        let year_dir = sessions_dir.join("2026");
        fs::create_dir_all(&year_dir).unwrap();

        let mut provider = MockProvider::new(ProviderKind::Codex, codex_caps(), root.clone());
        provider.data_map.insert(
            root.clone(),
            vec![DataEntry {
                source: ProviderKind::Codex,
                path: sessions_dir.clone(),
                kind: "目录",
                size_bytes: 4096,
                complete: true,
                updated: DateTime::<Utc>::from_timestamp(100, 0).unwrap(),
                description: "sessions".to_string(),
                impact: String::new(),
                basis: String::new(),
                action: "会话".to_string(),
                purge_target: None,
            }],
        );
        provider.data_map.insert(
            sessions_dir.clone(),
            vec![DataEntry {
                source: ProviderKind::Codex,
                path: year_dir,
                kind: "目录",
                size_bytes: 128,
                complete: true,
                updated: DateTime::<Utc>::from_timestamp(100, 0).unwrap(),
                description: "year".to_string(),
                impact: String::new(),
                basis: String::new(),
                action: "只读".to_string(),
                purge_target: None,
            }],
        );

        let mut app = TuiApp::new(vec![Box::new(provider)], Vec::new(), false);
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.data_dir.as_deref(), Some(root.as_path()));

        // Enter sessions/ subdirectory, then press R: must report root-level advice, not 128B.
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.data_dir.as_deref(), Some(sessions_dir.as_path()));
        app.handle_key(key(KeyCode::Char('R')));
        match app.overlay.as_ref() {
            Some(Overlay::DataAdvice { lines, .. }) => {
                assert!(lines.contains(&"total:4096".to_string()), "lines={lines:?}");
                assert!(
                    lines.contains(&"entries:sessions".to_string()),
                    "lines={lines:?}"
                );
            }
            other => panic!("expected DataAdvice overlay, got {other:?}"),
        }

        // Also verify fallback when jumping directly into a subdirectory without visiting root first.
        app.overlay = None;
        app.data_advice_cache.clear();
        app.handle_key(key(KeyCode::Char('R')));
        match app.overlay.as_ref() {
            Some(Overlay::DataAdvice { lines, .. }) => {
                assert!(lines.contains(&"total:4096".to_string()), "lines={lines:?}");
                assert!(
                    lines.contains(&"entries:sessions".to_string()),
                    "lines={lines:?}"
                );
            }
            other => panic!("expected DataAdvice overlay from fallback, got {other:?}"),
        }
    }

    #[test]
    fn test_tui_codex_archive_clears_stale_path_and_size() {
        let providers: Vec<Box<dyn Provider>> = vec![Box::new(MockProvider::new(
            ProviderKind::Codex,
            codex_caps(),
            PathBuf::from("/tmp/codex"),
        ))];
        let mut session = make_session(
            ProviderKind::Codex,
            "codex-1",
            300,
            Some(2048),
            "codex-session",
            "/tmp/project",
        );
        session.path = Some(PathBuf::from("/tmp/codex/sessions/2026/rollout-1.jsonl"));

        let mut app = TuiApp::new(providers, vec![session], false);
        app.handle_key(key(KeyCode::Char('a')));

        assert_eq!(app.sessions[0].state, "archived");
        assert_eq!(app.sessions[0].path, None);
        assert_eq!(app.sessions[0].size_bytes, None);
        assert_eq!(
            app.sessions[0].size_error.as_deref(),
            Some("归档状态已变更，文件路径待刷新")
        );
    }
}
