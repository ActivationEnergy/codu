mod dsh;
use crate::fs_util::{
    canonical_directory, compact_session_size_summary, data_size, display_width, expand_tilde,
    fit_text, fit_text_end, human_size, is_absolute_or_tilde, is_safe_session_id,
    session_size_summary, session_table_layout, shorten_home,
};
use crate::models::{
    DataEntry, DataSortKey, DeleteMode, PreviewMessage, ProviderKind, QuickFilter, Session,
    SessionRuntimeState, SortKey, annotate_current_dir, evaluate_delete_policy,
    filter_and_sort_data, filter_and_sort_sessions,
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
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const DETAIL_PREVIEW_MESSAGES: usize = 6;

const SESSION_SORT_ORDER: [SortKey; 8] = [
    SortKey::Smart,
    SortKey::Status,
    SortKey::Delete,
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

/// Scope for manual or post-resume session discovery refresh.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshTarget {
    All,
    Single(ProviderKind),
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

/// Prepared interactive resume command, optional working directory, and extra env vars.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeRequest {
    pub source: ProviderKind,
    pub session_id: String,
    pub command: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, PathBuf)>,
}

/// Active modal overlay rendered above the main table.
#[derive(Debug, Clone)]
pub enum Overlay {
    SessionDetail {
        session: Session,
        preview: Vec<PreviewMessage>,
    },
    DataDetail(DataEntry),
    Help,
    DataAdvice {
        title: String,
        lines: Vec<String>,
    },
    ConfirmDeleteOfficial {
        targets: Vec<Session>,
        skipped_running: usize,
        skipped_needs_local: usize,
        skipped_unavailable: usize,
        size_summary: String,
    },
    ConfirmDeleteStrict {
        official_targets: Vec<Session>,
        local_targets: Vec<Session>,
        unknown_count: usize,
        hidden_count: usize,
        skipped_dsh: usize,
        skipped_running: usize,
        skipped_needs_local: usize,
        skipped_unavailable: usize,
        size_summary: String,
    },
    ConfirmPurge {
        provider_idx: usize,
        proj_dir: PathBuf,
        target_path: String,
        preview: String,
    },
}

/// Pure, testable state machine for the interactive `codu` TUI.
pub struct TuiApp {
    pub providers: Vec<Box<dyn Provider>>,
    pub sessions: Vec<Session>,
    pub allow_local_delete: bool,
    pub directory_filter: Option<PathBuf>,
    pub launch_cwd: Option<PathBuf>,
    pub marked: HashSet<(ProviderKind, String)>,

    pub view: ActiveView,
    pub overlay: Option<Overlay>,

    pub source_filter: Option<ProviderKind>,
    pub quick_filter: QuickFilter,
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
    pending_copy: Option<Session>,
    detail_scroll: u16,
    dsh_note: Option<String>,
    pub pending_resume: Option<ResumeRequest>,
    pub pending_refresh: Option<RefreshTarget>,
    last_resumed_key: Option<(ProviderKind, String)>,
}

impl TuiApp {
    /// Construct a new TUI state machine.
    pub fn new(
        providers: Vec<Box<dyn Provider>>,
        mut sessions: Vec<Session>,
        allow_local_delete: bool,
        directory_filter: Option<PathBuf>,
        launch_cwd: Option<PathBuf>,
        initial_query: String,
    ) -> Self {
        if let Some(ref cwd) = launch_cwd {
            annotate_current_dir(&mut sessions, Some(cwd));
        }

        let (data_provider_idx, data_dir) = if providers.len() == 1 {
            (Some(0), Some(providers[0].root_dir()))
        } else {
            (None, None)
        };

        Self {
            providers,
            sessions,
            allow_local_delete,
            directory_filter,
            launch_cwd,
            marked: HashSet::new(),
            view: ActiveView::Sessions,
            overlay: None,
            source_filter: None,
            quick_filter: QuickFilter::All,
            session_query: initial_query,
            session_sort: SortKey::Smart,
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
            pending_copy: None,
            detail_scroll: 0,
            dsh_note: None,
            pending_resume: None,
            pending_refresh: None,
            last_resumed_key: None,
        }
    }

    fn provider_for(&self, kind: ProviderKind) -> Option<&dyn Provider> {
        self.providers
            .iter()
            .find(|p| p.kind() == kind)
            .map(|p| p.as_ref())
    }

    /// Return currently visible sessions after source filter, quick filter, search query, and sorting.
    pub fn visible_sessions(&self) -> Vec<Session> {
        filter_and_sort_sessions(
            &self.sessions,
            self.source_filter,
            self.quick_filter,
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
                    || entry
                        .root
                        .to_string_lossy()
                        .to_lowercase()
                        .contains(&needle)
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
    /// Checks `is_safe_session_id` and `session.can_resume` before asking the provider
    /// for the command, and sets `cwd` only when `session.cwd` is an existing directory.
    pub fn build_resume_request(&self, session: &Session) -> Result<ResumeRequest, String> {
        if !is_safe_session_id(&session.session_id) {
            return Err("会话 ID 包含非法字符，拒绝恢复".to_string());
        }
        if !session.can_resume {
            return Err(if session.runtime_state == SessionRuntimeState::Orphan {
                "AGY 孤儿会话缺少主记录，无法恢复".to_string()
            } else {
                "当前会话不支持恢复（可能缺少主记录或数据根目录不一致）".to_string()
            });
        }
        let provider = self
            .provider_for(session.source)
            .ok_or_else(|| format!("未找到 {} provider", session.source.label()))?;
        let command = provider.resume_command(session)?;
        if command.is_empty() {
            return Err("恢复命令为空".to_string());
        }
        let cwd = if is_absolute_or_tilde(&session.cwd) {
            let expanded = expand_tilde(Path::new(&session.cwd));
            if expanded.is_dir() {
                Some(expanded)
            } else {
                None
            }
        } else {
            None
        };
        let env = provider.resume_env();
        Ok(ResumeRequest {
            source: session.source,
            session_id: session.session_id.clone(),
            command,
            cwd,
            env,
        })
    }

    fn reanchor_session_selection(&mut self, anchor: Option<(ProviderKind, String)>) {
        let visible_after = self.visible_sessions();
        if visible_after.is_empty() {
            self.session_selected = 0;
            self.session_offset = 0;
        } else if let Some(key) = anchor
            && let Some(pos) = visible_after.iter().position(|s| s.key() == key)
        {
            self.session_selected = pos;
            if self.session_selected < self.session_offset {
                self.session_offset = self.session_selected;
            }
        } else {
            self.clamp_session_selection(visible_after.len());
        }
    }

    /// Re-run session discovery for one provider or all providers, preserving
    /// `directory_filter`, re-annotating `is_current_dir`, pruning stale marks,
    /// invalidating data advice cache, and re-anchoring cursor selection.
    pub fn execute_refresh(&mut self, target: RefreshTarget) {
        let visible_before = self.visible_sessions();
        let anchor_key = self
            .last_resumed_key
            .take()
            .or_else(|| visible_before.get(self.session_selected).map(Session::key));
        let dir_filter = self.directory_filter.as_deref();
        let mut fallback_notes: Vec<String> = Vec::new();

        let only = match target {
            RefreshTarget::All => None,
            RefreshTarget::Single(kind) => Some(kind),
        };
        let results =
            crate::providers::discover_sources(&self.providers, only, dir_filter, &|_| {});
        if results.is_empty() {
            self.status_message = Some("无法刷新来源".into());
            return;
        }
        for (kind, mut res) in results {
            if kind == ProviderKind::Dsh {
                if let Some(identity) = res.unreadable_root {
                    res.sessions.extend(
                        self.sessions
                            .iter()
                            .filter(|s| {
                                s.source == kind
                                    && s.dsh.as_ref().is_some_and(|m| m.root_id == Some(identity))
                            })
                            .cloned(),
                    );
                    if !res.sessions.is_empty() {
                        res.fallback_note = Some("DSH 读取失败，仍显示上次结果，请刷新".into());
                    }
                }
                self.dsh_note = res.fallback_note.clone();
            }
            if let Some(note) = res.fallback_note {
                fallback_notes.push(format!("{}: {note}", kind.label()));
            }
            annotate_current_dir(&mut res.sessions, self.launch_cwd.as_deref());
            self.sessions.retain(|s| s.source != kind);
            self.sessions.extend(res.sessions);
        }
        self.sessions.sort_by_key(|s| Reverse(s.updated));

        let valid_keys: HashSet<(ProviderKind, String)> =
            self.sessions.iter().map(Session::key).collect();
        self.marked.retain(|k| valid_keys.contains(k));
        self.data_advice_cache.clear();

        self.reanchor_session_selection(anchor_key);

        let base = match target {
            RefreshTarget::All => format!("已刷新全部会话（共 {} 条）", self.sessions.len()),
            RefreshTarget::Single(kind) => {
                format!(
                    "已刷新 {} 会话（当前共 {} 条）",
                    kind.label(),
                    self.sessions.len()
                )
            }
        };
        self.status_message = Some(if fallback_notes.is_empty() {
            base
        } else {
            format!("{base}；注意：{}", fallback_notes.join("；"))
        });
    }

    /// Refresh the current Data view entries (virtual provider roots or current directory).
    pub fn refresh_data_view(&mut self) -> Result<(), String> {
        if let Some(idx) = self.data_provider_idx {
            let Some(provider) = self.providers.get(idx) else {
                self.data_entries.clear();
                return Ok(());
            };
            let root = provider.root_dir();
            let dir = self.data_dir.clone().unwrap_or_else(|| root.clone());
            let mut result = Ok(());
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
                    let msg = format!("读取目录失败：{err}");
                    self.status_message = Some(msg.clone());
                    result = Err(msg);
                }
            }
            let count = self.visible_data_entries().len();
            self.clamp_data_selection(count);
            result
        } else {
            let mut roots = Vec::with_capacity(self.providers.len());
            for (idx, provider) in self.providers.iter().enumerate() {
                let root = provider.root_dir();
                let (size_bytes, complete, updated, status) = if !provider.data_root_is_safe() {
                    (0, false, DateTime::UNIX_EPOCH, "不可读取")
                } else if root.exists() {
                    let measure_root = if fs::symlink_metadata(&root)
                        .is_ok_and(|m| m.file_type().is_symlink())
                        && fs::metadata(&root).is_ok_and(|m| m.is_dir())
                    {
                        fs::canonicalize(&root).unwrap_or_else(|_| root.clone())
                    } else {
                        root.clone()
                    };
                    let (size, ok) = data_size(&measure_root, &mut HashSet::new());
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
            Ok(())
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

        let has_ctrl_only = key.modifiers.contains(KeyModifiers::CONTROL)
            && !key
                .modifiers
                .intersects(KeyModifiers::ALT | KeyModifiers::SUPER);
        if has_ctrl_only && matches!(key.code, KeyCode::Char('c' | 'C')) {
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

        if has_ctrl_only && matches!(key.code, KeyCode::Char('r' | 'R')) {
            match self.view {
                ActiveView::Sessions => {
                    self.pending_refresh = Some(RefreshTarget::All);
                }
                ActiveView::Data => {
                    self.data_advice_cache.clear();
                    if self.refresh_data_view().is_ok() {
                        self.status_message = Some("已刷新数据目录".to_string());
                    }
                }
            }
            return;
        }

        let has_cmd_mod = has_command_modifier(key.modifiers);
        match key.code {
            KeyCode::Tab if !has_cmd_mod => {
                self.view = match self.view {
                    ActiveView::Sessions => {
                        let _ = self.refresh_data_view();
                        ActiveView::Data
                    }
                    ActiveView::Data => ActiveView::Sessions,
                };
            }
            KeyCode::Char('q') if !has_cmd_mod => {
                self.should_quit = true;
            }
            KeyCode::Char('?') if !has_cmd_mod => {
                self.overlay = Some(Overlay::Help);
            }
            KeyCode::Char('/') if !has_cmd_mod => {
                self.search_active = true;
                self.search_input = match self.view {
                    ActiveView::Sessions => self.session_query.clone(),
                    ActiveView::Data => self.data_query.clone(),
                };
            }
            KeyCode::Esc if !has_cmd_mod => match self.view {
                ActiveView::Sessions => {
                    if !self.session_query.is_empty() {
                        self.session_query.clear();
                        self.session_selected = 0;
                        self.session_offset = 0;
                    } else {
                        self.quick_filter = QuickFilter::All;
                        self.source_filter = None;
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
        let has_cmd_mod = has_command_modifier(key.modifiers);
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
            KeyCode::Char(c) if !has_cmd_mod => {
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
        if has_command_modifier(key.modifiers) && matches!(key.code, KeyCode::Char(_)) {
            return;
        }
        let Some(overlay) = self.overlay.clone() else {
            return;
        };

        match overlay {
            Overlay::ConfirmDeleteOfficial {
                targets,
                skipped_running,
                skipped_needs_local,
                skipped_unavailable,
                ..
            } => match key.code {
                KeyCode::Char('y' | 'Y') => {
                    self.overlay = None;
                    self.execute_deletes(
                        &targets,
                        skipped_running,
                        skipped_needs_local,
                        skipped_unavailable,
                    );
                }
                KeyCode::Char('a' | 'A') => {
                    self.delete_confirm_all = true;
                    self.overlay = None;
                    self.execute_deletes(
                        &targets,
                        skipped_running,
                        skipped_needs_local,
                        skipped_unavailable,
                    );
                }
                _ => {
                    self.overlay = None;
                    self.status_message = Some("已取消删除".to_string());
                }
            },
            Overlay::ConfirmDeleteStrict {
                official_targets,
                local_targets,
                skipped_running,
                skipped_needs_local,
                skipped_unavailable,
                ..
            } => match key.code {
                KeyCode::Char('y' | 'Y') => {
                    self.overlay = None;
                    let mut all = official_targets;
                    all.extend(local_targets);
                    self.execute_deletes(
                        &all,
                        skipped_running,
                        skipped_needs_local,
                        skipped_unavailable,
                    );
                }
                KeyCode::Char('a' | 'A') => {
                    // High-risk deletions (local, unknown runtime state, or hidden marked targets)
                    // strictly ignore A (yes-to-all) until explicit y/Y or cancel.
                    self.status_message =
                        Some("高风险删除不支持 A（全部是），请按 y 确认或 n/Esc 取消".to_string());
                }
                KeyCode::Char('n' | 'N' | 'q') | KeyCode::Esc => {
                    self.overlay = None;
                    self.status_message = Some("已取消删除".to_string());
                }
                _ => {}
            },
            Overlay::ConfirmPurge {
                provider_idx,
                proj_dir,
                target_path,
                ..
            } => match key.code {
                KeyCode::Char('y' | 'Y') => {
                    self.overlay = None;
                    self.execute_purge(provider_idx, &proj_dir, &target_path);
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
            Overlay::SessionDetail { session, .. } if session.source == ProviderKind::Dsh => {
                self.dsh_key(&session, key.code)
            }
            Overlay::SessionDetail { session, .. } => match key.code {
                KeyCode::Char('r') => {
                    self.overlay = None;
                    match self.build_resume_request(&session) {
                        Ok(req) => self.pending_resume = Some(req),
                        Err(err) => self.status_message = Some(format!("无法恢复会话：{err}")),
                    }
                }
                KeyCode::Char('d') => {
                    self.overlay = None;
                    self.trigger_delete_targets(vec![session], None);
                }
                KeyCode::Esc
                | KeyCode::Enter
                | KeyCode::Left
                | KeyCode::Char('q' | 'h' | 'H' | '?') => {
                    self.overlay = None;
                }
                _ => {}
            },
            Overlay::DataDetail(_) | Overlay::Help | Overlay::DataAdvice { .. } => {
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
        if has_command_modifier(key.modifiers) && matches!(key.code, KeyCode::Char(_)) {
            return;
        }
        let visible = self.visible_sessions();
        let count = visible.len();
        // Never apply a destructive shortcut to hidden marks from an empty DSH view.
        if visible.is_empty()
            && matches!(key.code, KeyCode::Char('d' | 'a'))
            && (self.source_filter == Some(ProviderKind::Dsh) || self.dsh_query())
        {
            self.status_message = Some(crate::providers::dsh::READ_ONLY.into());
            return;
        }
        if let Some(session) = visible.get(self.session_selected)
            && session.source == ProviderKind::Dsh
            && matches!(key.code, KeyCode::Char('r' | 'c' | 'a' | 'd'))
        {
            self.dsh_key(session, key.code);
            return;
        }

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
            KeyCode::Char('f') => {
                self.quick_filter = self.quick_filter.next();
                self.session_selected = 0;
                self.session_offset = 0;
            }
            KeyCode::Char('0') => {
                let anchor = visible.get(self.session_selected).map(Session::key);
                self.session_sort = SortKey::Smart;
                self.reanchor_session_selection(anchor);
            }
            KeyCode::Char('1') => {
                let anchor = visible.get(self.session_selected).map(Session::key);
                self.session_sort = SortKey::Status;
                self.reanchor_session_selection(anchor);
            }
            KeyCode::Char('2') => {
                let anchor = visible.get(self.session_selected).map(Session::key);
                self.session_sort = SortKey::Delete;
                self.reanchor_session_selection(anchor);
            }
            KeyCode::Char('3') => {
                let anchor = visible.get(self.session_selected).map(Session::key);
                self.session_sort = SortKey::Size;
                self.reanchor_session_selection(anchor);
            }
            KeyCode::Char('4') => {
                let anchor = visible.get(self.session_selected).map(Session::key);
                self.session_sort = SortKey::Updated;
                self.reanchor_session_selection(anchor);
            }
            KeyCode::Char('5') => {
                let anchor = visible.get(self.session_selected).map(Session::key);
                self.session_sort = SortKey::Title;
                self.reanchor_session_selection(anchor);
            }
            KeyCode::Char('6') => {
                let anchor = visible.get(self.session_selected).map(Session::key);
                self.session_sort = SortKey::Cwd;
                self.reanchor_session_selection(anchor);
            }
            KeyCode::Char('7') => {
                let anchor = visible.get(self.session_selected).map(Session::key);
                self.session_sort = SortKey::Source;
                self.reanchor_session_selection(anchor);
            }
            KeyCode::Char('<' | ',') => {
                let anchor = visible.get(self.session_selected).map(Session::key);
                let idx = SESSION_SORT_ORDER
                    .iter()
                    .position(|&k| k == self.session_sort)
                    .unwrap_or(0);
                let prev = (idx + SESSION_SORT_ORDER.len() - 1) % SESSION_SORT_ORDER.len();
                self.session_sort = SESSION_SORT_ORDER[prev];
                self.reanchor_session_selection(anchor);
            }
            KeyCode::Char('>' | '.') => {
                let anchor = visible.get(self.session_selected).map(Session::key);
                let idx = SESSION_SORT_ORDER
                    .iter()
                    .position(|&k| k == self.session_sort)
                    .unwrap_or(0);
                let next = (idx + 1) % SESSION_SORT_ORDER.len();
                self.session_sort = SESSION_SORT_ORDER[next];
                self.reanchor_session_selection(anchor);
            }
            KeyCode::Char('o') => {
                let anchor = visible.get(self.session_selected).map(Session::key);
                self.session_desc = !self.session_desc;
                self.reanchor_session_selection(anchor);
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
                    self.open_detail(session);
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

        let hidden_count = if self.marked.is_empty() {
            0
        } else {
            let visible_keys: HashSet<(ProviderKind, String)> =
                visible.iter().map(Session::key).collect();
            targets
                .iter()
                .filter(|s| !visible_keys.contains(&s.key()))
                .count()
        };

        let skipped_dsh = targets
            .iter()
            .filter(|s| s.source == ProviderKind::Dsh)
            .count();
        let mut supported = Vec::new();
        let mut skipped_unsupported = 0usize;
        let mut skipped_running = 0usize;
        for session in targets {
            if session.source == ProviderKind::Dsh {
                continue;
            }
            let can_archive = self
                .provider_for(session.source)
                .is_some_and(|p| p.capabilities().can_archive);
            if !can_archive {
                skipped_unsupported += 1;
            } else if session.runtime_state == SessionRuntimeState::Running {
                skipped_running += 1;
            } else {
                supported.push(session);
            }
        }

        if supported.is_empty() {
            let mut reasons = Vec::new();
            if skipped_dsh > 0 {
                reasons.push(format!("跳过 DSH 只读项 {skipped_dsh} 条"));
            }
            if skipped_running > 0 {
                reasons.push(format!("正在运行禁止归档 {skipped_running} 个"));
            }
            if skipped_unsupported > 0 {
                reasons.push(format!("不支持归档/恢复 {skipped_unsupported} 个"));
            }
            if hidden_count > 0 {
                reasons.push(format!("含隐藏已标记 {hidden_count} 个"));
            }
            self.status_message = Some(format!("未执行归档/恢复：{}", reasons.join("，")));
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
                        if let Some(mut updated) = r.updated_session {
                            if updated.cwd == item.cwd {
                                updated.is_current_dir =
                                    item.is_current_dir || updated.is_current_dir;
                            }
                            *item = updated;
                        } else {
                            let unarchiving = item.state == "archived"
                                || item.runtime_state == SessionRuntimeState::Archived;
                            if unarchiving {
                                item.state = "active".to_string();
                                item.status = "unknown".to_string();
                                item.runtime_state = SessionRuntimeState::Unknown;
                            } else {
                                item.state = "archived".to_string();
                                item.status = "archived".to_string();
                                item.runtime_state = SessionRuntimeState::Archived;
                            }
                            if item.source == ProviderKind::Codex {
                                item.path = None;
                                item.size_bytes = None;
                                item.size_error =
                                    Some("归档状态已变更，文件路径待刷新".to_string());
                            }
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
            let visible_count = self.visible_sessions().len();
            self.clamp_session_selection(visible_count);
        }
        let mut parts = Vec::new();
        if skipped_dsh > 0 {
            parts.push(format!("跳过 DSH 只读项 {skipped_dsh} 条"));
        }
        if ok_count > 0 || fail_count == 0 {
            parts.push(format!("已归档/恢复 {ok_count} 个会话"));
        }
        if fail_count > 0 {
            parts.push(format!("失败 {fail_count} 个（{last_err}）"));
        }
        if skipped_running > 0 {
            parts.push(format!("已跳过运行中禁归档 {skipped_running} 个会话"));
        }
        if skipped_unsupported > 0 {
            parts.push(format!("已跳过不支持归档的 {skipped_unsupported} 个会话"));
        }
        if hidden_count > 0 {
            parts.push(format!("本次包含 {hidden_count} 个隐藏已标记会话"));
        }
        self.status_message = Some(parts.join("；"));
    }

    fn trigger_delete(&mut self, visible: &[Session]) {
        let targets = self.action_targets(visible);
        if targets.is_empty() {
            return;
        }
        let visible_keys: HashSet<(ProviderKind, String)> =
            visible.iter().map(Session::key).collect();
        self.trigger_delete_targets(targets, Some(&visible_keys));
    }

    fn trigger_delete_targets(
        &mut self,
        targets: Vec<Session>,
        visible_keys: Option<&HashSet<(ProviderKind, String)>>,
    ) {
        if targets.is_empty() {
            return;
        }

        let mut official = Vec::new();
        let mut local = Vec::new();
        let mut skipped_running = 0usize;
        let mut skipped_needs_local = 0usize;
        let mut skipped_unavailable = 0usize;
        let mut single_skip_reason: Option<String> = None;
        let target_total = targets.len();
        let skipped_dsh = targets
            .iter()
            .filter(|s| s.source == ProviderKind::Dsh)
            .count();

        for session in targets {
            let assessment = evaluate_delete_policy(&session, self.allow_local_delete);
            match assessment.mode {
                DeleteMode::Official => official.push(session),
                DeleteMode::Local => local.push(session),
                DeleteMode::BlockedRunning => {
                    skipped_running += 1;
                    if target_total == 1 {
                        single_skip_reason = Some(assessment.reason);
                    }
                }
                DeleteMode::NeedsLocalFlag => {
                    skipped_needs_local += 1;
                    if target_total == 1 {
                        single_skip_reason = Some(assessment.reason);
                    }
                }
                DeleteMode::Unavailable => {
                    skipped_unavailable += 1;
                    if target_total == 1 {
                        single_skip_reason = Some(assessment.reason);
                    }
                }
            }
        }

        if official.is_empty() && local.is_empty() {
            if skipped_dsh == target_total {
                self.status_message = Some(format!("跳过 DSH 只读项 {skipped_dsh} 条，未执行删除"));
            } else if let Some(reason) = single_skip_reason {
                self.status_message = Some(format!("无法删除：{reason}"));
            } else {
                let mut parts = Vec::new();
                if skipped_running > 0 {
                    parts.push(format!("运行中禁删 {skipped_running} 个"));
                }
                if skipped_needs_local > 0 {
                    parts.push(format!(
                        "需 --allow-local-delete 授权 {skipped_needs_local} 个"
                    ));
                }
                if skipped_unavailable > 0 {
                    parts.push(format!("不可删 {skipped_unavailable} 个"));
                }
                self.status_message = Some(format!("选中的会话均不可删除（{}）", parts.join("，")));
            }
            return;
        }

        let has_local = !local.is_empty();
        let unknown_count = official
            .iter()
            .chain(local.iter())
            .filter(|s| s.runtime_state == SessionRuntimeState::Unknown)
            .count();
        let hidden_count = match visible_keys {
            Some(keys) => official
                .iter()
                .chain(local.iter())
                .filter(|s| !keys.contains(&s.key()))
                .count(),
            None => 0,
        };

        if !has_local && unknown_count == 0 && hidden_count == 0 && skipped_dsh == 0 {
            if self.delete_confirm_all {
                self.execute_deletes(
                    &official,
                    skipped_running,
                    skipped_needs_local,
                    skipped_unavailable,
                );
            } else {
                let size_summary = session_size_summary(&official);
                self.overlay = Some(Overlay::ConfirmDeleteOfficial {
                    targets: official,
                    skipped_running,
                    skipped_needs_local,
                    skipped_unavailable,
                    size_summary,
                });
            }
        } else {
            // Any high-risk condition (local delete, unknown runtime state, or hidden marks)
            // MUST ignore prior delete_confirm_all and require explicit y/Y.
            let mut combined = official.clone();
            combined.extend(local.iter().cloned());
            let size_summary = session_size_summary(&combined);
            self.overlay = Some(Overlay::ConfirmDeleteStrict {
                official_targets: official,
                local_targets: local,
                unknown_count,
                hidden_count,
                skipped_dsh,
                skipped_running,
                skipped_needs_local,
                skipped_unavailable,
                size_summary,
            });
        }
    }

    fn execute_deletes(
        &mut self,
        targets: &[Session],
        skipped_running: usize,
        skipped_needs_local: usize,
        skipped_unavailable: usize,
    ) {
        let mut groups: Vec<(ProviderKind, Vec<Session>)> = Vec::new();
        for session in targets {
            if let Some((_, group)) = groups.iter_mut().find(|(k, _)| *k == session.source) {
                group.push(session.clone());
            } else {
                groups.push((session.source, vec![session.clone()]));
            }
        }

        let mut deleted_keys: HashSet<(ProviderKind, String)> = HashSet::new();
        let mut transitioned_to_orphan = 0usize;
        let mut updated_other = 0usize;
        let mut fail_count = 0usize;
        let mut last_err = String::new();

        for (kind, group) in groups {
            let Some(provider) = self.provider_for(kind) else {
                fail_count += group.len();
                continue;
            };
            let results = provider.delete_sessions(&group, self.allow_local_delete);
            let mut results_iter = results.into_iter();
            for session in group {
                let Some(res) = results_iter.next() else {
                    fail_count += 1;
                    continue;
                };
                if res.ok {
                    let key = session.key();
                    self.marked.remove(&key);
                    if let Some(updated) = res.updated_session {
                        if let Some(slot) = self.sessions.iter_mut().find(|s| s.key() == key) {
                            let mut replacement = updated;
                            if replacement.cwd == slot.cwd {
                                replacement.is_current_dir =
                                    slot.is_current_dir || replacement.is_current_dir;
                            }
                            if replacement.runtime_state == SessionRuntimeState::Orphan {
                                transitioned_to_orphan += 1;
                            } else {
                                updated_other += 1;
                            }
                            *slot = replacement;
                        }
                    } else {
                        deleted_keys.insert(key);
                    }
                } else {
                    fail_count += 1;
                    last_err = res.detail;
                }
            }
        }

        let deleted_count = deleted_keys.len();
        if !deleted_keys.is_empty() {
            self.sessions.retain(|s| !deleted_keys.contains(&s.key()));
            self.marked.retain(|k| !deleted_keys.contains(k));
        }
        if deleted_count > 0 || transitioned_to_orphan > 0 || updated_other > 0 {
            self.data_advice_cache.clear();
        }

        let new_visible_count = self.visible_sessions().len();
        self.clamp_session_selection(new_visible_count);

        let mut parts = Vec::new();
        if deleted_count > 0
            || (transitioned_to_orphan == 0 && updated_other == 0 && fail_count == 0)
        {
            parts.push(format!("已删除 {deleted_count} 个会话"));
        }
        if transitioned_to_orphan > 0 {
            parts.push(format!(
                "已删除主记录并转为 orphan 孤儿会话 {transitioned_to_orphan} 个"
            ));
        }
        if updated_other > 0 {
            parts.push(format!("已更新状态 {updated_other} 个会话"));
        }
        if fail_count > 0 {
            parts.push(format!("失败 {fail_count} 个（{last_err}）"));
        }
        let total_skipped = skipped_running + skipped_needs_local + skipped_unavailable;
        if total_skipped > 0 {
            parts.push(format!(
                "已跳过 {total_skipped} 个不支持删除的会话（运行中 {skipped_running}，需授权 {skipped_needs_local}，不可删 {skipped_unavailable}）"
            ));
        }
        self.status_message = Some(parts.join("；"));
    }

    fn data_selection_anchor(&self) -> (Option<usize>, Option<PathBuf>) {
        if self.data_provider_idx.is_none() {
            let roots = self.visible_virtual_roots();
            (roots.get(self.data_selected).map(|r| r.provider_idx), None)
        } else {
            let entries = self.visible_data_entries();
            (
                None,
                entries.get(self.data_selected).map(|e| e.path.clone()),
            )
        }
    }

    fn reanchor_data_selection(
        &mut self,
        root_anchor: Option<usize>,
        entry_anchor: Option<PathBuf>,
    ) {
        if self.data_provider_idx.is_none() {
            let roots = self.visible_virtual_roots();
            if roots.is_empty() {
                self.data_selected = 0;
                self.data_offset = 0;
            } else if let Some(idx) = root_anchor
                && let Some(pos) = roots.iter().position(|r| r.provider_idx == idx)
            {
                self.data_selected = pos;
                if self.data_selected < self.data_offset {
                    self.data_offset = self.data_selected;
                }
            } else {
                self.clamp_data_selection(roots.len());
            }
        } else {
            let entries = self.visible_data_entries();
            if entries.is_empty() {
                self.data_selected = 0;
                self.data_offset = 0;
            } else if let Some(path) = entry_anchor
                && let Some(pos) = entries.iter().position(|e| e.path == path)
            {
                self.data_selected = pos;
                if self.data_selected < self.data_offset {
                    self.data_offset = self.data_selected;
                }
            } else {
                self.clamp_data_selection(entries.len());
            }
        }
    }

    fn handle_data_key(&mut self, key: KeyEvent) {
        if has_command_modifier(key.modifiers) && matches!(key.code, KeyCode::Char(_)) {
            return;
        }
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
            KeyCode::Char('1') => {
                let (r_anchor, e_anchor) = self.data_selection_anchor();
                self.data_sort = DataSortKey::Name;
                self.reanchor_data_selection(r_anchor, e_anchor);
            }
            KeyCode::Char('2') => {
                let (r_anchor, e_anchor) = self.data_selection_anchor();
                self.data_sort = DataSortKey::Size;
                self.reanchor_data_selection(r_anchor, e_anchor);
            }
            KeyCode::Char('3') => {
                let (r_anchor, e_anchor) = self.data_selection_anchor();
                self.data_sort = DataSortKey::Updated;
                self.reanchor_data_selection(r_anchor, e_anchor);
            }
            KeyCode::Char('4') => {
                let (r_anchor, e_anchor) = self.data_selection_anchor();
                self.data_sort = DataSortKey::Action;
                self.reanchor_data_selection(r_anchor, e_anchor);
            }
            KeyCode::Char('<' | ',') => {
                let (r_anchor, e_anchor) = self.data_selection_anchor();
                let idx = DATA_SORT_ORDER
                    .iter()
                    .position(|&k| k == self.data_sort)
                    .unwrap_or(0);
                let prev = (idx + DATA_SORT_ORDER.len() - 1) % DATA_SORT_ORDER.len();
                self.data_sort = DATA_SORT_ORDER[prev];
                self.reanchor_data_selection(r_anchor, e_anchor);
            }
            KeyCode::Char('>' | '.') => {
                let (r_anchor, e_anchor) = self.data_selection_anchor();
                let idx = DATA_SORT_ORDER
                    .iter()
                    .position(|&k| k == self.data_sort)
                    .unwrap_or(0);
                let next = (idx + 1) % DATA_SORT_ORDER.len();
                self.data_sort = DATA_SORT_ORDER[next];
                self.reanchor_data_selection(r_anchor, e_anchor);
            }
            KeyCode::Char('o') => {
                let (r_anchor, e_anchor) = self.data_selection_anchor();
                self.data_desc = !self.data_desc;
                self.reanchor_data_selection(r_anchor, e_anchor);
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
                        let _ = self.refresh_data_view();
                    }
                } else {
                    let entries = self.visible_data_entries();
                    if let Some(entry) = entries.get(self.data_selected) {
                        if entry.kind == "目录" {
                            self.data_dir = Some(entry.path.clone());
                            self.data_query.clear();
                            self.data_selected = 0;
                            self.data_offset = 0;
                            let _ = self.refresh_data_view();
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
                    self.status_message = Some("根目录只读；请按 Enter 进入目录后操作".to_string());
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
                let _ = self.refresh_data_view();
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
        let _ = self.refresh_data_view();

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
            let had_quick_filter = self.quick_filter != QuickFilter::All;
            let had_query = !self.session_query.is_empty();
            self.view = ActiveView::Sessions;
            self.source_filter = Some(entry.source);
            self.quick_filter = QuickFilter::All;
            if had_query {
                self.session_query.clear();
            }
            self.session_sort = SortKey::Size;
            self.session_desc = true;
            self.session_selected = 0;
            self.session_offset = 0;
            let mut notes = Vec::new();
            if had_quick_filter {
                notes.push("已重置快捷筛选");
            }
            if had_query {
                notes.push("已清空原搜索词");
            }
            self.status_message = Some(if notes.is_empty() {
                format!("已跳转至 {} 会话视图（按大小倒序）", entry.source.label())
            } else {
                format!(
                    "已跳转至 {} 会话视图（按大小倒序；{}）",
                    entry.source.label(),
                    notes.join("、")
                )
            });
            return;
        }

        if entry.action == "清理"
            && let Some(target) = entry.purge_target.clone()
        {
            let target_canon = canonical_directory(Path::new(&target));
            let has_running = self.sessions.iter().any(|s| {
                s.source == ProviderKind::Claude
                    && s.runtime_state == SessionRuntimeState::Running
                    && is_absolute_or_tilde(&s.cwd)
                    && canonical_directory(Path::new(&s.cwd)) == target_canon
            });
            if has_running {
                self.status_message = Some(format!(
                    "检测到项目 {} 存在正在运行的 Claude 会话，禁止执行 purge",
                    shorten_home(&target)
                ));
                return;
            }
            let Some(provider) = self.providers.get(idx) else {
                return;
            };
            let dry_run = provider.purge_project(&entry.path, &target, true);
            if !dry_run.ok {
                self.status_message = Some(format!("预览清理失败：{}", dry_run.detail));
                return;
            }
            self.overlay = Some(Overlay::ConfirmPurge {
                provider_idx: idx,
                proj_dir: entry.path,
                target_path: target,
                preview: dry_run.detail,
            });
            return;
        }

        self.status_message = Some(format!("只读项，不支持直接删除：{}", entry.impact));
    }

    fn execute_purge(&mut self, provider_idx: usize, proj_dir: &Path, target_path: &str) {
        let Some(provider) = self.providers.get(provider_idx) else {
            return;
        };
        let res = provider.purge_project(proj_dir, target_path, false);
        if !res.ok {
            self.status_message = Some(format!("项目清理失败：{}", res.detail));
            return;
        }

        let target_canon = canonical_directory(Path::new(target_path));
        let proj_canon = canonical_directory(proj_dir);
        let mut pruned_keys: HashSet<(ProviderKind, String)> = HashSet::new();
        for session in &self.sessions {
            if session.source != ProviderKind::Claude {
                continue;
            }
            let matches_cwd = is_absolute_or_tilde(&session.cwd)
                && canonical_directory(Path::new(&session.cwd)) == target_canon;
            let matches_proj_path = session
                .path
                .as_ref()
                .is_some_and(|p| canonical_directory(p).starts_with(&proj_canon));
            if matches_cwd || matches_proj_path {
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
        let refresh_res = self.refresh_data_view();
        self.pending_refresh = Some(RefreshTarget::Single(ProviderKind::Claude));
        let mut status = format!(
            "已清理项目 {}（移除 {pruned_count} 条内存会话）：{}",
            shorten_home(target_path),
            res.detail
        );
        if let Err(err) = refresh_res {
            status.push_str(&format!("（{err}）"));
        }
        self.status_message = Some(status);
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

        let visible_sessions = if self.view == ActiveView::Sessions {
            self.visible_sessions()
        } else {
            Vec::new()
        };

        self.render_top_bar(frame, chunks[0]);
        self.render_context_bar(frame, chunks[1], &visible_sessions);
        match self.view {
            ActiveView::Sessions => {
                self.render_sessions_table(frame, chunks[2], chunks[3], &visible_sessions)
            }
            ActiveView::Data => self.render_data_table(frame, chunks[2], chunks[3]),
        }
        self.render_bottom_bar(
            frame,
            chunks[4],
            visible_sessions.get(self.session_selected),
        );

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
            let left_w: usize = spans.iter().map(|s| display_width(&s.content)).sum();
            let badge_w = display_width(badge);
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

        let bar =
            Paragraph::new(Line::from(spans)).style(Style::default().bg(Color::Rgb(24, 28, 36)));
        frame.render_widget(bar, area);
    }

    fn render_context_bar(&self, frame: &mut Frame<'_>, area: Rect, visible_sessions: &[Session]) {
        let width = area.width as usize;
        let (left, right) = match self.view {
            ActiveView::Sessions => {
                let mut counts: HashMap<ProviderKind, usize> = HashMap::new();
                let mut cur_dir_count = 0usize;
                for s in &self.sessions {
                    *counts.entry(s.source).or_insert(0) += 1;
                    if s.is_current_dir {
                        cur_dir_count += 1;
                    }
                }
                let mut count_parts = Vec::new();
                for p in &self.providers {
                    let c = counts.get(&p.kind()).copied().unwrap_or(0);
                    count_parts.push(format!("{}:{c}", p.kind().as_str()));
                }
                let mut left_parts = Vec::new();
                let mut deferred_marked: Option<String> = None;
                if !self.marked.is_empty() {
                    let visible_keys: HashSet<(ProviderKind, String)> =
                        visible_sessions.iter().map(Session::key).collect();
                    let hidden_marked_count = self
                        .marked
                        .iter()
                        .filter(|k| !visible_keys.contains(k))
                        .count();
                    if hidden_marked_count > 0 {
                        left_parts.push(format!(
                            "已选:{}(含隐藏:{hidden_marked_count})",
                            self.marked.len()
                        ));
                    } else {
                        deferred_marked = Some(format!("已选:{}", self.marked.len()));
                    }
                }
                if let Some(note) = &self.dsh_note {
                    left_parts.push(format!("DSH {note}"));
                }
                left_parts.push(count_parts.join(" "));
                if cur_dir_count > 0 {
                    left_parts.push(format!("当前目录:{cur_dir_count}"));
                }
                if let Some(marked_str) = deferred_marked {
                    left_parts.push(marked_str);
                }
                if let Some(src) = self.source_filter {
                    left_parts.push(format!("源:{}", src.as_str()));
                }
                if self.quick_filter != QuickFilter::All {
                    left_parts.push(format!("筛选:{}", self.quick_filter.label()));
                }
                if !self.session_query.is_empty() {
                    left_parts.push(format!("搜索:{}", self.session_query));
                }
                let arrow = if self.session_desc { "↓" } else { "↑" };
                let right = format!(
                    "{} │ 排序:{}{arrow}",
                    compact_session_size_summary(visible_sessions),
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

        let right_w = display_width(&right);
        let left_w = width.saturating_sub(right_w + 2);
        let line = format!(" {} {}", fit_text(&left, left_w), right);
        let bar = Paragraph::new(line).style(Style::default().fg(Color::Yellow));
        frame.render_widget(bar, area);
    }

    fn render_sessions_table(
        &mut self,
        frame: &mut Frame<'_>,
        header_area: Rect,
        body_area: Rect,
        visible: &[Session],
    ) {
        let width = header_area.width as usize;
        let layout = session_table_layout(width);
        let arrow = if self.session_desc { "↓" } else { "↑" };
        let col_label = |key: SortKey, name: &str| -> String {
            if self.session_sort == key {
                format!("{name}{arrow}")
            } else {
                name.to_string()
            }
        };

        let mut header_parts = vec![
            "  ".to_string(),
            fit_text(&col_label(SortKey::Source, "SRC"), 6),
            " ".to_string(),
            fit_text(&col_label(SortKey::Status, "STATUS"), 8),
            " ".to_string(),
            fit_text(&col_label(SortKey::Delete, "DEL"), 6),
            " ".to_string(),
            format!("{:>7}", col_label(SortKey::Size, "SIZE")),
            " ".to_string(),
        ];
        if layout.updated_width > 0 {
            header_parts.push(fit_text(
                &col_label(SortKey::Updated, "UPDATED"),
                layout.updated_width,
            ));
            header_parts.push("  ".to_string());
        }
        header_parts.push(fit_text(
            &col_label(SortKey::Title, "NAME / INTRO"),
            layout.title_width,
        ));
        if layout.cwd_width > 0 {
            header_parts.push("  ".to_string());
            header_parts.push(fit_text(&col_label(SortKey::Cwd, "CWD"), layout.cwd_width));
        }

        frame.render_widget(
            Paragraph::new(header_parts.concat()).style(
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
            ),
            header_area,
        );

        let rows_height = body_area.height as usize;
        if visible.is_empty() {
            let empty = Paragraph::new(format!(" （{}）", self.empty_sessions_hint()))
                .style(Style::default().fg(Color::DarkGray));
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
            let is_selected = i == self.session_selected;
            let is_dsh = session.source == ProviderKind::Dsh;
            let is_marked = self.marked.contains(&session.key());
            let del_mode = evaluate_delete_policy(session, self.allow_local_delete).mode;

            let selected_style = Style::default()
                .fg(Color::Black)
                .bg(Color::White)
                .add_modifier(Modifier::BOLD);
            let base_style = if is_selected {
                selected_style
            } else if is_marked {
                Style::default().fg(Color::LightYellow)
            } else {
                Style::default()
            };
            let marker_style = if is_selected {
                selected_style
            } else if is_marked {
                Style::default()
                    .fg(Color::LightYellow)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            let status_style = if is_selected {
                selected_style
            } else {
                runtime_state_style(session.runtime_state)
            };
            let del_style = if is_selected {
                selected_style
            } else {
                delete_mode_style(del_mode)
            };
            let cur_dir_style = if is_selected {
                selected_style
            } else {
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            };

            let marker = if is_marked { "* " } else { "  " };
            let mut spans = vec![
                Span::styled(marker, marker_style),
                Span::styled(fit_text(session.source.as_str(), 6), base_style),
                Span::styled(" ", base_style),
                Span::styled(
                    fit_text(
                        if is_dsh {
                            "未探测"
                        } else {
                            session.runtime_state.as_str()
                        },
                        8,
                    ),
                    status_style,
                ),
                Span::styled(" ", base_style),
                Span::styled(
                    fit_text(
                        if is_dsh {
                            "只读"
                        } else {
                            del_mode.tui_label()
                        },
                        6,
                    ),
                    del_style,
                ),
                Span::styled(" ", base_style),
                Span::styled(format!("{:>7}", human_size(session.size_bytes)), base_style),
                Span::styled(" ", base_style),
            ];

            if layout.updated_width > 0 {
                let fmt = if is_dsh && session.dsh.as_ref().is_some_and(|m| m.has_mtime) {
                    if layout.updated_width >= 16 {
                        "%y-%m-%d %H:%M*"
                    } else {
                        "%m%d %H:%M*"
                    }
                } else if layout.updated_width >= 16 {
                    "%Y-%m-%d %H:%M"
                } else {
                    "%m-%d %H:%M"
                };
                let updated = session
                    .updated
                    .with_timezone(&Local)
                    .format(fmt)
                    .to_string();
                spans.push(Span::styled(
                    fit_text(&updated, layout.updated_width),
                    base_style,
                ));
                spans.push(Span::styled("  ", base_style));
            }

            if layout.title_width >= 4 {
                if session.is_current_dir {
                    spans.push(Span::styled("@ ", cur_dir_style));
                } else {
                    spans.push(Span::styled("  ", base_style));
                }
                spans.push(Span::styled(
                    fit_text(&session.title, layout.title_width - 2),
                    base_style,
                ));
            } else {
                spans.push(Span::styled(
                    fit_text(&session.title, layout.title_width),
                    base_style,
                ));
            }

            if layout.cwd_width > 0 {
                spans.push(Span::styled("  ", base_style));
                spans.push(Span::styled(
                    fit_text_end(&display_cwd(&session.cwd), layout.cwd_width),
                    base_style,
                ));
            }

            lines.push(Line::from(spans));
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
                Paragraph::new(" （目录为空或无匹配项）")
                    .style(Style::default().fg(Color::DarkGray)),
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

    fn render_bottom_bar(&self, frame: &mut Frame<'_>, area: Rect, selected: Option<&Session>) {
        let (text, style) = if self.search_active {
            (
                format!(
                    " /{}█  [Enter 确认  Esc 取消/清除  支持空格AND与 src:/status:/state:/del:/cwd:]",
                    self.search_input
                ),
                Style::default().fg(Color::Black).bg(Color::Yellow),
            )
        } else if let Some(msg) = &self.status_message {
            (
                format!(" {msg}"),
                Style::default()
                    .fg(Color::LightCyan)
                    .bg(Color::Rgb(24, 28, 36)),
            )
        } else {
            let hint = match self.view {
                ActiveView::Sessions if selected.is_some_and(|s| s.source == ProviderKind::Dsh) => {
                    " Enter 核对  c 复制 ID  / 搜索  Ctrl+R 刷新  * 日志修改时间"
                }
                ActiveView::Sessions => {
                    " / 搜索  f 筛选  s 源  0-7/o 排序  Space 标记  a 归档  d 删除  r 恢复  Ctrl+R 刷新  Tab 数据  ? 帮助"
                }
                ActiveView::Data => {
                    " j/k 移动  Enter/l 进入  h/← 返回  1-4/o 排序  / 搜索  i 详情  R 建议  d 操作  Ctrl+R 刷新  Tab 会话  ? 帮助"
                }
            };
            (
                hint.to_string(),
                Style::default().fg(Color::Gray).bg(Color::Rgb(24, 28, 36)),
            )
        };

        frame.render_widget(Paragraph::new(text).style(style), area);
    }

    fn render_overlay(&mut self, frame: &mut Frame<'_>, area: Rect, overlay: &Overlay) {
        match overlay {
            Overlay::SessionDetail { session, preview } if session.source == ProviderKind::Dsh => {
                dsh::detail(frame, area, session, preview, &mut self.detail_scroll);
            }
            Overlay::SessionDetail { session, preview } => {
                let modal_area = centered_rect(88, 84, area);
                frame.render_widget(Clear, modal_area);

                let assessment = evaluate_delete_policy(session, self.allow_local_delete);
                let inner_w = modal_area.width.saturating_sub(2) as usize;
                let inner_h = modal_area.height.saturating_sub(2) as usize;
                let body_h = inner_h.saturating_sub(1);

                let build_meta_lines = |compact: bool| -> Vec<Line<'static>> {
                    let cwd_display = display_cwd(&session.cwd);
                    let path_display = session
                        .path
                        .as_deref()
                        .map(|p| shorten_home(&p.to_string_lossy()))
                        .unwrap_or_else(|| "无".to_string());
                    let title_budget = inner_w.saturating_sub(12).max(20);
                    let (cwd_text, path_text, title_text) = if compact {
                        (
                            fit_text_end(&cwd_display, title_budget)
                                .trim_end()
                                .to_string(),
                            fit_text_end(&path_display, title_budget)
                                .trim_end()
                                .to_string(),
                            fit_text(&session.title, title_budget)
                                .trim_end()
                                .to_string(),
                        )
                    } else {
                        (cwd_display, path_display, session.title.clone())
                    };
                    let mut lines = vec![
                        Line::from(format!("来源: {}", session.source.label())),
                        Line::from(format!("会话 ID: {}", session.session_id)),
                        Line::from(format!(
                            "状态: {} (原始: {}, state: {})",
                            session.runtime_state.as_str(),
                            session.status,
                            session.state
                        )),
                        Line::from(format!(
                            "可删性: {} — {}",
                            assessment.mode.tui_label(),
                            assessment.reason
                        )),
                        Line::from(format!(
                            "更新时间: {}",
                            session
                                .updated
                                .with_timezone(&Local)
                                .format("%Y-%m-%d %H:%M:%S")
                        )),
                        Line::from(format!("大小: {}", human_size(session.size_bytes))),
                        Line::from(format!(
                            "工作目录: {}{}",
                            cwd_text,
                            if session.is_current_dir {
                                " [当前目录]"
                            } else {
                                ""
                            }
                        )),
                        Line::from(format!("本地路径: {path_text}")),
                        Line::from(format!("名称/简介: {title_text}")),
                    ];
                    if let Some(err) = &session.size_error {
                        let err_text = if compact {
                            fit_text(err, title_budget).trim_end().to_string()
                        } else {
                            err.clone()
                        };
                        lines.push(Line::from(format!("大小说明: {err_text}")));
                    }
                    lines.push(Line::from(Span::styled(
                        "--- 近期对话预览 ---",
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    )));
                    lines
                };

                let mut body_lines = build_meta_lines(false);
                let mut meta_rows: usize = body_lines
                    .iter()
                    .map(|line| wrapped_visual_rows(line, inner_w))
                    .sum();
                if !preview.is_empty() && meta_rows.saturating_add(2) > body_h {
                    body_lines = build_meta_lines(true);
                    meta_rows = body_lines
                        .iter()
                        .map(|line| wrapped_visual_rows(line, inner_w))
                        .sum();
                }

                if preview.is_empty() {
                    body_lines.push(Line::from(Span::styled(
                        "  （暂无可预览的对话内容）",
                        Style::default().fg(Color::DarkGray),
                    )));
                } else {
                    let avail_rows = body_h.saturating_sub(meta_rows).max(1);
                    let mut selected_msgs: Vec<&PreviewMessage> = Vec::new();
                    if avail_rows == 1 {
                        if let Some(last) = preview.last() {
                            selected_msgs.push(last);
                        }
                    } else if preview.len() <= avail_rows {
                        selected_msgs.extend(preview.iter());
                    } else {
                        selected_msgs.push(&preview[0]);
                        let tail_start = preview.len().saturating_sub(avail_rows - 1);
                        selected_msgs.extend(preview[tail_start.max(1)..].iter());
                    }
                    let build_preview_lines = |per_msg_lines: usize| -> Vec<Line<'static>> {
                        let max_text_w = inner_w
                            .saturating_sub(9)
                            .saturating_mul(per_msg_lines)
                            .max(20);
                        selected_msgs
                            .iter()
                            .map(|msg| {
                                let normalized = crate::fs_util::normalize_text(&msg.text);
                                let fitted =
                                    fit_text(&normalized, max_text_w).trim_end().to_string();
                                let role_style = if msg.role == "用户" {
                                    Style::default().fg(Color::Yellow)
                                } else {
                                    Style::default().fg(Color::Green)
                                };
                                Line::from(vec![
                                    Span::styled(format!("  [{}] ", msg.role), role_style),
                                    Span::raw(fitted),
                                ])
                            })
                            .collect()
                    };
                    let preview_lines = if avail_rows >= selected_msgs.len() * 2 {
                        let two_line = build_preview_lines(2);
                        let two_rows: usize = two_line
                            .iter()
                            .map(|line| wrapped_visual_rows(line, inner_w))
                            .sum();
                        if two_rows <= avail_rows {
                            two_line
                        } else {
                            build_preview_lines(1)
                        }
                    } else {
                        build_preview_lines(1)
                    };
                    body_lines.extend(preview_lines);
                }

                let footer = Line::from(Span::styled(
                    " r 恢复  d 删除  Esc/q/h 返回",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ));
                render_split_modal(
                    frame,
                    modal_area,
                    " 会话详情 ",
                    Color::Cyan,
                    body_lines,
                    footer,
                );
            }
            Overlay::ConfirmDeleteOfficial {
                targets,
                skipped_running,
                skipped_needs_local,
                skipped_unavailable,
                size_summary,
            } => {
                let modal_area = centered_rect(84, 78, area);
                frame.render_widget(Clear, modal_area);

                let mut body_lines = vec![
                    Line::from(format!(
                        "确认通过官方接口永久删除 {} 个会话？",
                        targets.len()
                    )),
                    Line::from(format!("大小汇总: {size_summary}")),
                ];
                if let Some(skipped_line) = format_skipped_summary(
                    *skipped_running,
                    *skipped_needs_local,
                    *skipped_unavailable,
                ) {
                    body_lines.push(Line::from(skipped_line));
                }
                body_lines.push(Line::from("待删目标预览:"));
                body_lines.extend(build_target_preview_lines(
                    targets,
                    self.allow_local_delete,
                    modal_area.width.saturating_sub(4) as usize,
                ));

                let footer = Line::from(Span::styled(
                    " [y/N/A=本次运行以后全部是]",
                    Style::default()
                        .fg(Color::LightRed)
                        .add_modifier(Modifier::BOLD),
                ));
                render_split_modal(
                    frame,
                    modal_area,
                    " 确认删除 ",
                    Color::LightRed,
                    body_lines,
                    footer,
                );
            }
            Overlay::ConfirmDeleteStrict {
                official_targets,
                local_targets,
                unknown_count,
                hidden_count,
                skipped_dsh,
                skipped_running,
                skipped_needs_local,
                skipped_unavailable,
                size_summary,
            } => {
                let modal_area = centered_rect(84, 78, area);
                frame.render_widget(Clear, modal_area);

                let has_local = !local_targets.is_empty();
                let title = if has_local {
                    " 确认本地/高风险删除 "
                } else {
                    " 确认高风险删除 "
                };
                let border_color = if has_local {
                    Color::Red
                } else {
                    Color::LightRed
                };

                let mut body_lines = Vec::new();
                if has_local {
                    body_lines.push(Line::from(Span::styled(
                        "⚠ 含本地文件/目录删除，可能遗留外部索引引用",
                        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                    )));
                }
                if *unknown_count > 0 {
                    body_lines.push(Line::from(Span::styled(
                        format!("⚠ 含 {unknown_count} 个运行状态未知会话，未能确认是否正在运行"),
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD),
                    )));
                }
                if *skipped_dsh > 0 {
                    body_lines.push(Line::from(format!(
                        "跳过 DSH 只读项 {skipped_dsh} 条（已计入不可删）"
                    )));
                }
                if *hidden_count > 0 {
                    body_lines.push(Line::from(Span::styled(
                        format!("⚠ 含 {hidden_count} 个被当前搜索/筛选隐藏的已标记会话"),
                        Style::default()
                            .fg(Color::LightMagenta)
                            .add_modifier(Modifier::BOLD),
                    )));
                }
                body_lines.push(Line::from(format!(
                    "待删除：官方删除 {} 个，本地删除 {} 个（总大小 {size_summary}）",
                    official_targets.len(),
                    local_targets.len()
                )));
                if let Some(skipped_line) = format_skipped_summary(
                    *skipped_running,
                    *skipped_needs_local,
                    *skipped_unavailable,
                ) {
                    body_lines.push(Line::from(skipped_line));
                }

                let mut combined = Vec::with_capacity(official_targets.len() + local_targets.len());
                combined.extend(local_targets.iter().cloned());
                combined.extend(official_targets.iter().cloned());
                body_lines.push(Line::from("待删目标预览:"));
                body_lines.extend(build_target_preview_lines(
                    &combined,
                    self.allow_local_delete,
                    modal_area.width.saturating_sub(4) as usize,
                ));

                let footer = Line::from(Span::styled(
                    " 确认执行？[y/N]（高风险操作不支持 A 全部是）",
                    Style::default()
                        .fg(border_color)
                        .add_modifier(Modifier::BOLD),
                ));
                render_split_modal(frame, modal_area, title, border_color, body_lines, footer);
            }
            Overlay::ConfirmPurge {
                target_path,
                preview,
                ..
            } => {
                let modal_area = centered_rect(84, 78, area);
                frame.render_widget(Clear, modal_area);

                let mut body_lines = vec![
                    Line::from(format!("目标项目: {:?}", shorten_home(target_path))),
                    Line::from("--- dry-run 预览 ---"),
                ];
                for line in preview.lines() {
                    body_lines.push(Line::from(line.to_string()));
                }
                let footer = Line::from(Span::styled(
                    " 确认执行 claude purge --yes？[y/N]（不支持 A）",
                    Style::default()
                        .fg(Color::LightRed)
                        .add_modifier(Modifier::BOLD),
                ));
                render_split_modal(
                    frame,
                    modal_area,
                    " 确认清理 Claude 项目 ",
                    Color::LightRed,
                    body_lines,
                    footer,
                );
            }
            _ => {
                let modal_area = centered_rect(84, 78, area);
                frame.render_widget(Clear, modal_area);

                let (title, lines, border_color) = match overlay {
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
                            "s / f        循环筛选来源 / 快捷筛选（全部/当前目录/可删/运行中）"
                                .to_string(),
                            "0-7 / 1-4    选择排序列（0 智能）；</> 切换列；o 切换升降序"
                                .to_string(),
                            "/  Esc       搜索（空格AND及 src:/status:/state:/del:/cwd:）；Esc 分步清空"
                                .to_string(),
                            "Space        标记/取消标记会话（供批量 a/d 操作）".to_string(),
                            "a / d / r    归档恢复 / 删除 / 进入恢复会话".to_string(),
                            "DSH 只读     c 复制 ID，r 查找说明，* 为日志修改时间".into(),
                            "Ctrl+R       刷新会话列表（或当前数据目录）".to_string(),
                            "Enter/l, h   进入详情（支持预览与 r/d）或目录 / 返回上级".to_string(),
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
                    Overlay::SessionDetail { .. }
                    | Overlay::ConfirmDeleteOfficial { .. }
                    | Overlay::ConfirmDeleteStrict { .. }
                    | Overlay::ConfirmPurge { .. } => unreachable!(),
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
    }
}

fn display_cwd(raw: &str) -> String {
    let short = shorten_home(raw);
    if short.trim() != short || short.chars().any(char::is_control) {
        format!("{short:?}")
    } else {
        short
    }
}

fn runtime_state_style(state: SessionRuntimeState) -> Style {
    match state {
        SessionRuntimeState::Running => Style::default()
            .fg(Color::LightGreen)
            .add_modifier(Modifier::BOLD),
        SessionRuntimeState::Idle => Style::default().fg(Color::Green),
        SessionRuntimeState::Archived => Style::default().fg(Color::DarkGray),
        SessionRuntimeState::Orphan => Style::default().fg(Color::Yellow),
        SessionRuntimeState::Unknown => Style::default().fg(Color::LightYellow),
    }
}

fn delete_mode_style(mode: DeleteMode) -> Style {
    match mode {
        DeleteMode::Official => Style::default().fg(Color::Cyan),
        DeleteMode::Local => Style::default().fg(Color::LightRed),
        DeleteMode::BlockedRunning => Style::default().fg(Color::Red),
        DeleteMode::NeedsLocalFlag => Style::default().fg(Color::Yellow),
        DeleteMode::Unavailable => Style::default().fg(Color::DarkGray),
    }
}

fn format_skipped_summary(
    skipped_running: usize,
    skipped_needs_local: usize,
    skipped_unavailable: usize,
) -> Option<String> {
    let total = skipped_running + skipped_needs_local + skipped_unavailable;
    if total == 0 {
        return None;
    }
    let mut parts = Vec::new();
    if skipped_running > 0 {
        parts.push(format!("运行中禁删 {skipped_running} 个"));
    }
    if skipped_needs_local > 0 {
        parts.push(format!("需授权 {skipped_needs_local} 个"));
    }
    if skipped_unavailable > 0 {
        parts.push(format!("不可删 {skipped_unavailable} 个"));
    }
    Some(format!(
        "已跳过 {total} 个不支持删除的会话（{}）",
        parts.join("，")
    ))
}

fn build_target_preview_lines(
    targets: &[Session],
    allow_local_delete: bool,
    inner_width: usize,
) -> Vec<Line<'static>> {
    const MAX_PREVIEW_TARGETS: usize = 4;
    let total = targets.len();
    let title_budget = (inner_width / 3).clamp(14, 24);
    let cwd_budget = inner_width.saturating_sub(title_budget + 28).clamp(10, 22);

    let mut lines: Vec<Line<'static>> = targets
        .iter()
        .take(MAX_PREVIEW_TARGETS)
        .map(|s| {
            let del_label = evaluate_delete_policy(s, allow_local_delete)
                .mode
                .tui_label();
            let title_or_id = if s.title.trim().is_empty() {
                s.session_id.as_str()
            } else {
                s.title.as_str()
            };
            Line::from(format!(
                "  - {} [{}|{}] {} ({})",
                s.source.as_str(),
                s.runtime_state.as_str(),
                del_label,
                fit_text(title_or_id, title_budget).trim_end(),
                fit_text_end(&display_cwd(&s.cwd), cwd_budget).trim_end(),
            ))
        })
        .collect();

    if total > MAX_PREVIEW_TARGETS {
        lines.push(Line::from(format!("  …等共 {total} 个")));
    }
    lines
}

fn render_split_modal(
    frame: &mut Frame<'_>,
    modal_area: Rect,
    title: &str,
    border_color: Color,
    body_lines: Vec<Line<'_>>,
    footer: Line<'_>,
) {
    let block = Block::default()
        .borders(Borders::ALL)
        .title(title)
        .border_style(Style::default().fg(border_color));
    let inner = block.inner(modal_area);
    frame.render_widget(block, modal_area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(inner);

    let body = Paragraph::new(body_lines).wrap(Wrap { trim: false });
    frame.render_widget(body, chunks[0]);
    frame.render_widget(Paragraph::new(footer), chunks[1]);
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

fn wrapped_visual_rows(line: &Line<'_>, width: usize) -> usize {
    let max_w = width.max(1);
    let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
    if text.is_empty() {
        return 1;
    }

    let mut rows = 1usize;
    let mut col = 0usize;
    let mut chars = text.chars().peekable();
    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() {
            let mut ws_w = 0usize;
            while let Some(&c) = chars.peek() {
                if !c.is_whitespace() {
                    break;
                }
                ws_w += unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
                chars.next();
            }
            if col + ws_w <= max_w {
                col += ws_w;
            } else if chars.peek().is_some() {
                rows += 1;
                col = 0;
            }
        } else {
            let mut word = String::new();
            let mut word_w = 0usize;
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() {
                    break;
                }
                word.push(c);
                word_w += unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
                chars.next();
            }
            if col + word_w <= max_w {
                col += word_w;
            } else {
                if col > 0 {
                    rows += 1;
                    col = 0;
                }
                if word_w <= max_w {
                    col = word_w;
                } else {
                    for wc in word.chars() {
                        let cw = unicode_width::UnicodeWidthChar::width(wc).unwrap_or(0);
                        if col + cw > max_w && col > 0 {
                            rows += 1;
                            col = cw.min(max_w);
                        } else {
                            col += cw;
                        }
                    }
                }
            }
        }
    }
    rows
}

fn has_command_modifier(modifiers: KeyModifiers) -> bool {
    modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
}

fn run_resume_process(req: &ResumeRequest) -> String {
    let mut cmd = Command::new(&req.command[0]);
    cmd.args(&req.command[1..]);
    if let Some(dir) = &req.cwd {
        cmd.current_dir(dir);
    }
    if !req.env.is_empty() {
        cmd.envs(req.env.iter().map(|(k, v)| (k.as_str(), v.as_os_str())));
    }
    match cmd.status() {
        Ok(status) if status.success() => "已从会话返回".to_string(),
        Ok(status) => format!("会话进程退出，状态码：{status}"),
        Err(err) => format!("启动恢复命令失败：{err}"),
    }
}

struct TerminalGuard {
    active: bool,
}

impl TerminalGuard {
    fn new() -> Self {
        Self { active: true }
    }

    fn restore(&mut self) {
        if self.active {
            self.active = false;
            let _ = disable_raw_mode();
            let mut stdout = io::stdout();
            let _ = execute!(stdout, LeaveAlternateScreen, crossterm::cursor::Show);
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Run the interactive full-screen TUI event loop.
pub fn run_tui(
    providers: Vec<Box<dyn Provider>>,
    sessions: Vec<Session>,
    allow_local_delete: bool,
    directory_filter: Option<PathBuf>,
    launch_cwd: Option<PathBuf>,
    initial_query: String,
    dsh_note: Option<String>,
) -> io::Result<()> {
    let mut guard = TerminalGuard::new();
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut app = TuiApp::new(
        providers,
        sessions,
        allow_local_delete,
        directory_filter,
        launch_cwd,
        initial_query,
    );
    app.dsh_note = dsh_note;
    let result = (|| -> io::Result<()> {
        loop {
            terminal.draw(|frame| app.render(frame))?;

            if app.should_quit {
                break;
            }

            if let Some(target) = app.pending_refresh.take() {
                let prev_status = app.status_message.clone();
                let refresh_label = match target {
                    RefreshTarget::All => "正在刷新全部来源会话...".to_string(),
                    RefreshTarget::Single(kind) => format!("正在刷新 {} 会话...", kind.label()),
                };
                app.status_message = Some(refresh_label);
                terminal.draw(|frame| app.render(frame))?;

                app.execute_refresh(target);
                app.status_message = match (prev_status, app.status_message.take()) {
                    (Some(prev), Some(curr)) => Some(format!("{prev}；{curr}")),
                    (Some(prev), None) => Some(prev),
                    (None, curr) => curr,
                };
                continue;
            }

            if let Some(request) = app.pending_copy.take() {
                app.finish_copy(&request, dsh::copy_local);
                continue;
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
                app.last_resumed_key = Some((req.source, req.session_id));
                app.pending_refresh = Some(RefreshTarget::Single(req.source));
                continue;
            }

            if event::poll(Duration::from_millis(100))?
                && let Event::Key(key) = event::read()?
            {
                app.handle_key(key);
            }
        }
        Ok(())
    })();

    drop(terminal);
    guard.restore();

    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{ActionResult, DiscoveryResult, ProviderCapabilities, SessionRuntimeState};
    use chrono::TimeZone;
    use std::sync::{Arc, Mutex};
    use tempfile::TempDir;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl_key(ch: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
    }

    fn make_session(
        source: ProviderKind,
        id: &str,
        secs: i64,
        size: Option<u64>,
        title: &str,
        cwd: &str,
    ) -> Session {
        let (has_official_delete, has_local_delete, path) = match source {
            ProviderKind::Dsh => (false, false, None),
            ProviderKind::Codex => (true, false, None),
            ProviderKind::Agy => (
                false,
                true,
                Some(PathBuf::from(format!("/tmp/agy/brain/{id}"))),
            ),
            ProviderKind::Claude => (
                false,
                true,
                Some(PathBuf::from(format!(
                    "/tmp/claude/projects/demo/{id}.jsonl"
                ))),
            ),
        };
        Session {
            dsh: None,
            source,
            updated: Utc.timestamp_opt(secs, 0).single().unwrap(),
            state: "active".to_string(),
            status: "idle".to_string(),
            runtime_state: SessionRuntimeState::Idle,
            can_resume: true,
            has_official_delete,
            has_local_delete,
            is_current_dir: false,
            session_id: id.to_string(),
            size_bytes: size,
            size_error: None,
            title: title.to_string(),
            cwd: cwd.to_string(),
            path,
        }
    }

    fn buffer_text(buf: &ratatui::buffer::Buffer) -> String {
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
    }

    struct MockProvider {
        kind: ProviderKind,
        label: &'static str,
        caps: ProviderCapabilities,
        root: PathBuf,
        deleted: Arc<Mutex<Vec<String>>>,
        delete_batches: Arc<Mutex<Vec<Vec<String>>>>,
        archived: Arc<Mutex<Vec<String>>>,
        purge_calls: Arc<Mutex<Vec<(String, bool)>>>,
        discover_calls: Arc<Mutex<Vec<Option<PathBuf>>>>,
        discovered_sessions: Arc<Mutex<Vec<Session>>>,
        preview_messages: Vec<PreviewMessage>,
        delete_overrides: Arc<Mutex<HashMap<String, ActionResult>>>,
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
                delete_batches: Arc::new(Mutex::new(Vec::new())),
                archived: Arc::new(Mutex::new(Vec::new())),
                purge_calls: Arc::new(Mutex::new(Vec::new())),
                discover_calls: Arc::new(Mutex::new(Vec::new())),
                discovered_sessions: Arc::new(Mutex::new(Vec::new())),
                preview_messages: Vec::new(),
                delete_overrides: Arc::new(Mutex::new(HashMap::new())),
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
            directory: Option<&Path>,
            _progress: &dyn Fn(String),
        ) -> DiscoveryResult {
            self.discover_calls
                .lock()
                .unwrap()
                .push(directory.map(Path::to_path_buf));
            DiscoveryResult {
                unreadable_root: None,
                sessions: self.discovered_sessions.lock().unwrap().clone(),
                fallback_note: None,
            }
        }
        fn delete_sessions(
            &self,
            sessions: &[Session],
            allow_local_delete: bool,
        ) -> Vec<ActionResult> {
            self.delete_batches
                .lock()
                .unwrap()
                .push(sessions.iter().map(|s| s.session_id.clone()).collect());
            sessions
                .iter()
                .map(|s| self.delete_session(s, allow_local_delete))
                .collect()
        }
        fn delete_session(&self, session: &Session, allow_local_delete: bool) -> ActionResult {
            if let Some(override_res) = self
                .delete_overrides
                .lock()
                .unwrap()
                .get(&session.session_id)
                .cloned()
            {
                if override_res.ok {
                    self.deleted
                        .lock()
                        .unwrap()
                        .push(session.session_id.clone());
                }
                return override_res;
            }
            if !self.caps.can_delete_official && !(self.caps.can_delete_local && allow_local_delete)
            {
                return ActionResult::err("refused");
            }
            self.deleted
                .lock()
                .unwrap()
                .push(session.session_id.clone());
            ActionResult::ok("deleted")
        }
        fn toggle_archive(&self, session: &Session) -> ActionResult {
            if !self.caps.can_archive || session.runtime_state == SessionRuntimeState::Running {
                return ActionResult::err("refused");
            }
            self.archived
                .lock()
                .unwrap()
                .push(session.session_id.clone());
            ActionResult {
                ok: true,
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
        fn session_preview(&self, _session: &Session, max_messages: usize) -> Vec<PreviewMessage> {
            self.preview_messages
                .iter()
                .take(max_messages)
                .cloned()
                .collect()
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
        fn purge_project(&self, _dir: &Path, target_path: &str, dry_run: bool) -> ActionResult {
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
    fn test_tui_smart_sort_default_and_sort_keys_0_to_7() {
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
        let mut app = TuiApp::new(providers, sessions, false, None, None, String::new());

        assert_eq!(app.session_sort, SortKey::Smart);
        assert!(app.session_desc);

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
            ('2', SortKey::Delete),
            ('3', SortKey::Size),
            ('4', SortKey::Updated),
            ('5', SortKey::Title),
            ('6', SortKey::Cwd),
            ('7', SortKey::Source),
            ('0', SortKey::Smart),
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
    fn test_tui_quick_filter_cycle_and_two_step_esc() {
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
        let mut s_cur = make_session(ProviderKind::Codex, "c-cur", 400, Some(10), "cur", "/cur");
        s_cur.is_current_dir = true;

        let mut s_run = make_session(ProviderKind::Codex, "c-run", 300, Some(10), "run", "/other");
        s_run.runtime_state = SessionRuntimeState::Running;
        s_run.status = "active".to_string();

        let s_del = make_session(ProviderKind::Codex, "c-del", 200, Some(10), "del", "/other");
        let s_unavail = make_session(ProviderKind::Agy, "a-needs", 100, Some(10), "agy", "/other");

        let mut app = TuiApp::new(
            providers,
            vec![s_cur, s_run, s_del, s_unavail],
            false,
            None,
            None,
            String::new(),
        );

        assert_eq!(app.quick_filter, QuickFilter::All);
        assert_eq!(app.visible_sessions().len(), 4);

        app.handle_key(key(KeyCode::Char('f')));
        assert_eq!(app.quick_filter, QuickFilter::CurrentDir);
        let ids: Vec<_> = app
            .visible_sessions()
            .iter()
            .map(|s| s.session_id.clone())
            .collect();
        assert_eq!(ids, vec!["c-cur"]);

        app.handle_key(key(KeyCode::Char('f')));
        assert_eq!(app.quick_filter, QuickFilter::Deletable);
        let ids: Vec<_> = app
            .visible_sessions()
            .iter()
            .map(|s| s.session_id.clone())
            .collect();
        assert_eq!(ids, vec!["c-cur", "c-del"]);

        app.handle_key(key(KeyCode::Char('f')));
        assert_eq!(app.quick_filter, QuickFilter::Running);
        let ids: Vec<_> = app
            .visible_sessions()
            .iter()
            .map(|s| s.session_id.clone())
            .collect();
        assert_eq!(ids, vec!["c-run"]);

        app.handle_key(key(KeyCode::Char('f')));
        assert_eq!(app.quick_filter, QuickFilter::All);
        assert_eq!(app.visible_sessions().len(), 4);

        // Apply source_filter, quick_filter, and search query; advance cursor/offset
        app.handle_key(key(KeyCode::Char('s'))); // Codex
        app.handle_key(key(KeyCode::Char('f'))); // CurrentDir
        app.handle_key(key(KeyCode::Char('/')));
        app.handle_key(key(KeyCode::Char('c')));
        app.handle_key(key(KeyCode::Enter));
        app.session_selected = 1;
        app.session_offset = 1;

        // First Esc: clears search_query ONLY
        app.handle_key(key(KeyCode::Esc));
        assert!(app.session_query.is_empty());
        assert_eq!(app.quick_filter, QuickFilter::CurrentDir);
        assert_eq!(app.source_filter, Some(ProviderKind::Codex));
        assert_eq!(app.session_selected, 0);
        assert_eq!(app.session_offset, 0);

        // Move selection again then second Esc: resets quick_filter + source_filter + selection + offset
        app.session_selected = 2;
        app.session_offset = 1;
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.quick_filter, QuickFilter::All);
        assert_eq!(app.source_filter, None);
        assert_eq!(app.session_selected, 0);
        assert_eq!(app.session_offset, 0);
        assert_eq!(app.visible_sessions().len(), 4);
    }

    #[test]
    fn test_tui_session_detail_d_deletes_only_viewed_session_and_r_resumes() {
        let mut codex =
            MockProvider::new(ProviderKind::Codex, codex_caps(), PathBuf::from("/tmp/c"));
        codex.preview_messages = vec![
            PreviewMessage {
                role: "用户".to_string(),
                text: "First prompt".to_string(),
            },
            PreviewMessage {
                role: "助手".to_string(),
                text: "Final reply".to_string(),
            },
        ];

        let s_a = make_session(ProviderKind::Codex, "A", 300, Some(100), "Session A", "/a");
        let s_b = make_session(ProviderKind::Codex, "B", 200, Some(100), "Session B", "/b");
        let s_c = make_session(ProviderKind::Codex, "C", 100, Some(100), "Session C", "/c");

        let mut app = TuiApp::new(
            vec![Box::new(codex)],
            vec![s_a, s_b, s_c],
            false,
            None,
            None,
            String::new(),
        );

        // Mark A and B
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char(' ')));
        assert_eq!(app.marked.len(), 2);

        // Move cursor to unmarked C and open SessionDetail
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Enter));
        match &app.overlay {
            Some(Overlay::SessionDetail { session, preview }) => {
                assert_eq!(session.session_id, "C");
                assert_eq!(preview.len(), 2);
            }
            other => panic!("expected SessionDetail, got {other:?}"),
        }

        // Press 'd' inside detail -> closes overlay and targets ONLY [C]
        app.handle_key(key(KeyCode::Char('d')));
        match &app.overlay {
            Some(Overlay::ConfirmDeleteOfficial { targets, .. }) => {
                assert_eq!(targets.len(), 1);
                assert_eq!(targets[0].session_id, "C");
            }
            other => panic!("expected ConfirmDeleteOfficial for C only, got {other:?}"),
        }

        // Cancel confirm, re-open detail on C, press 'r' -> closes overlay and sets pending_resume for C
        app.handle_key(key(KeyCode::Char('n')));
        assert!(app.overlay.is_none());
        app.handle_key(key(KeyCode::Enter));
        assert!(matches!(app.overlay, Some(Overlay::SessionDetail { .. })));
        app.handle_key(key(KeyCode::Char('r')));
        assert!(app.overlay.is_none());
        let req = app
            .pending_resume
            .take()
            .expect("pending_resume should be set");
        assert_eq!(req.source, ProviderKind::Codex);
        assert_eq!(req.session_id, "C");
        assert_eq!(req.command, vec!["codex", "resume", "C"]);

        // build_resume_request checks can_resume and is_safe_session_id
        let mut orphan = make_session(ProviderKind::Agy, "orphan-1", 50, Some(10), "orphan", "/o");
        orphan.can_resume = false;
        assert!(app.build_resume_request(&orphan).is_err());

        let unsafe_sess = make_session(ProviderKind::Codex, "--bad", 50, Some(10), "bad", "/b");
        assert!(app.build_resume_request(&unsafe_sess).is_err());
    }

    #[test]
    fn test_tui_confirm_delete_strict_for_unknown_local_and_hidden_marks() {
        use ratatui::backend::TestBackend;

        // 1) Official Unknown session -> ConfirmDeleteStrict with unknown_count=1, local_targets empty, ignores A, no "本地删除" in title
        let codex = MockProvider::new(ProviderKind::Codex, codex_caps(), PathBuf::from("/tmp/c"));
        let codex_deleted = Arc::clone(&codex.deleted);
        let mut s_unknown_official = make_session(
            ProviderKind::Codex,
            "cx-unk",
            200,
            Some(100),
            "unknown codex",
            "/proj-a",
        );
        s_unknown_official.runtime_state = SessionRuntimeState::Unknown;
        s_unknown_official.status = "notLoaded".to_string();

        let mut app = TuiApp::new(
            vec![Box::new(codex)],
            vec![s_unknown_official],
            false,
            None,
            None,
            String::new(),
        );
        app.delete_confirm_all = true;
        app.handle_key(key(KeyCode::Char('d')));
        match &app.overlay {
            Some(Overlay::ConfirmDeleteStrict {
                official_targets,
                local_targets,
                unknown_count,
                hidden_count,
                ..
            }) => {
                assert_eq!(official_targets.len(), 1);
                assert!(local_targets.is_empty());
                assert_eq!(*unknown_count, 1);
                assert_eq!(*hidden_count, 0);
            }
            other => panic!("expected ConfirmDeleteStrict, got {other:?}"),
        }
        // Pressing 'A' must be ignored
        app.handle_key(key(KeyCode::Char('A')));
        assert!(matches!(
            app.overlay,
            Some(Overlay::ConfirmDeleteStrict { .. })
        ));
        assert!(codex_deleted.lock().unwrap().is_empty());

        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        let rendered = buffer_text(terminal.backend().buffer());
        assert!(
            !rendered.contains("确认本地删除"),
            "must not show false local delete title: {rendered}"
        );
        assert!(rendered.contains("未知"), "rendered={rendered}");
        assert!(
            rendered.contains("cx-unk") || rendered.contains("unknown codex"),
            "rendered={rendered}"
        );

        // 2) Claude Unknown local session -> BOTH local_targets.len() == 1 AND unknown_count == 1
        let claude = MockProvider::new(
            ProviderKind::Claude,
            claude_caps(),
            PathBuf::from("/tmp/cl"),
        );
        let mut s_claude_unk = make_session(
            ProviderKind::Claude,
            "cl-unk",
            200,
            Some(100),
            "claude unk",
            "/proj-a",
        );
        s_claude_unk.runtime_state = SessionRuntimeState::Unknown;
        s_claude_unk.status = "unknown".to_string();

        let mut app2 = TuiApp::new(
            vec![Box::new(claude)],
            vec![s_claude_unk],
            true,
            None,
            None,
            String::new(),
        );
        app2.delete_confirm_all = true;
        app2.handle_key(key(KeyCode::Char('d')));
        match &app2.overlay {
            Some(Overlay::ConfirmDeleteStrict {
                official_targets,
                local_targets,
                unknown_count,
                hidden_count,
                ..
            }) => {
                assert!(official_targets.is_empty());
                assert_eq!(local_targets.len(), 1);
                assert_eq!(*unknown_count, 1);
                assert_eq!(*hidden_count, 0);
            }
            other => panic!("expected ConfirmDeleteStrict, got {other:?}"),
        }
        terminal.draw(|frame| app2.render(frame)).unwrap();
        let rendered2 = buffer_text(terminal.backend().buffer());
        assert!(
            rendered2.contains("本地文件/目录删除"),
            "rendered2={rendered2}"
        );
        assert!(rendered2.contains("运行状态未知"), "rendered2={rendered2}");

        // 3) Marking Idle Codex sessions in Project A, searching Project B, pressing d -> ConfirmDeleteStrict with hidden_count > 0, ignores A
        let codex3 = MockProvider::new(ProviderKind::Codex, codex_caps(), PathBuf::from("/tmp/c3"));
        let codex3_deleted = Arc::clone(&codex3.deleted);
        let s_a1 = make_session(
            ProviderKind::Codex,
            "a1",
            300,
            Some(50),
            "task in A1",
            "/proj-a",
        );
        let s_a2 = make_session(
            ProviderKind::Codex,
            "a2",
            250,
            Some(50),
            "task in A2",
            "/proj-a",
        );
        let s_b1 = make_session(
            ProviderKind::Codex,
            "b1",
            100,
            Some(50),
            "task in B",
            "/proj-b",
        );
        let mut app3 = TuiApp::new(
            vec![Box::new(codex3)],
            vec![s_a1, s_a2, s_b1],
            false,
            None,
            None,
            String::new(),
        );
        app3.delete_confirm_all = true;
        // Mark a1 and a2
        app3.handle_key(key(KeyCode::Char(' ')));
        app3.handle_key(key(KeyCode::Char('j')));
        app3.handle_key(key(KeyCode::Char(' ')));
        // Search Project B so a1 and a2 are hidden
        app3.handle_key(key(KeyCode::Char('/')));
        for ch in "proj-b".chars() {
            app3.handle_key(key(KeyCode::Char(ch)));
        }
        app3.handle_key(key(KeyCode::Enter));
        assert_eq!(app3.visible_sessions().len(), 1);

        // Context bar must show hidden marked count
        terminal.draw(|frame| app3.render(frame)).unwrap();
        let ctx_rendered = buffer_text(terminal.backend().buffer());
        assert!(
            ctx_rendered.contains("已选:2(含隐藏:2)"),
            "ctx_rendered={ctx_rendered}"
        );

        // Press 'd' -> ConfirmDeleteStrict with hidden_count = 2 and ignores 'A'
        app3.handle_key(key(KeyCode::Char('d')));
        match &app3.overlay {
            Some(Overlay::ConfirmDeleteStrict {
                official_targets,
                local_targets,
                unknown_count,
                hidden_count,
                ..
            }) => {
                assert_eq!(official_targets.len(), 2);
                assert!(local_targets.is_empty());
                assert_eq!(*unknown_count, 0);
                assert_eq!(*hidden_count, 2);
            }
            other => panic!("expected ConfirmDeleteStrict with hidden_count, got {other:?}"),
        }
        app3.handle_key(key(KeyCode::Char('A')));
        assert!(matches!(
            app3.overlay,
            Some(Overlay::ConfirmDeleteStrict { .. })
        ));
        assert!(codex3_deleted.lock().unwrap().is_empty());

        terminal.draw(|frame| app3.render(frame)).unwrap();
        let rendered3 = buffer_text(terminal.backend().buffer());
        assert!(rendered3.contains("隐藏"), "rendered3={rendered3}");
        assert!(rendered3.contains("task in A1"), "rendered3={rendered3}");
    }

    #[test]
    fn test_tui_agy_delete_orphan_transition_and_archive_running_guard() {
        // 1) AGY delete -> ActionResult.updated_session = Some(orphan)
        let agy = MockProvider::new(
            ProviderKind::Agy,
            ProviderCapabilities {
                can_archive: false,
                can_delete_official: true,
                can_delete_local: true,
                can_resume: true,
                can_purge_project: false,
            },
            PathBuf::from("/tmp/agy"),
        );
        let mut s_agy = make_session(
            ProviderKind::Agy,
            "agy-1",
            200,
            Some(4096),
            "agy task",
            "/cur",
        );
        s_agy.has_official_delete = true;
        s_agy.has_local_delete = false;
        s_agy.is_current_dir = true;
        s_agy.path = Some(PathBuf::from("/tmp/agy/conversations/agy-1.pb"));

        let mut orphan = s_agy.clone();
        orphan.state = "orphan".to_string();
        orphan.status = "orphan".to_string();
        orphan.runtime_state = SessionRuntimeState::Orphan;
        orphan.can_resume = false;
        orphan.has_official_delete = false;
        orphan.has_local_delete = true;
        orphan.size_bytes = Some(2048);
        orphan.path = Some(PathBuf::from("/tmp/agy/brain/agy-1"));

        agy.delete_overrides.lock().unwrap().insert(
            "agy-1".to_string(),
            ActionResult::ok_updated("cleaned .pb, brain remains", orphan),
        );

        // 2) Codex running / idle / archived for archive tests
        let codex = MockProvider::new(
            ProviderKind::Codex,
            codex_caps(),
            PathBuf::from("/tmp/codex"),
        );
        let codex_archived = Arc::clone(&codex.archived);
        let mut s_running = make_session(
            ProviderKind::Codex,
            "cx-run",
            300,
            Some(100),
            "running",
            "/other",
        );
        s_running.runtime_state = SessionRuntimeState::Running;
        s_running.status = "active".to_string();

        let s_idle = make_session(
            ProviderKind::Codex,
            "cx-idle",
            250,
            Some(100),
            "idle",
            "/other",
        );

        let mut s_arch = make_session(
            ProviderKind::Codex,
            "cx-arch",
            200,
            Some(100),
            "arch",
            "/other",
        );
        s_arch.state = "archived".to_string();
        s_arch.status = "archived".to_string();
        s_arch.runtime_state = SessionRuntimeState::Archived;

        let mut app = TuiApp::new(
            vec![Box::new(agy), Box::new(codex)],
            vec![s_agy, s_running, s_idle, s_arch],
            false,
            None,
            None,
            String::new(),
        );

        // Delete agy-1 (which is first because is_current_dir = true)
        app.handle_key(key(KeyCode::Char(' '))); // mark agy-1
        app.handle_key(key(KeyCode::Char('d')));
        assert!(matches!(
            app.overlay,
            Some(Overlay::ConfirmDeleteOfficial { .. })
        ));
        app.handle_key(key(KeyCode::Char('y')));

        assert!(
            !app.marked
                .contains(&(ProviderKind::Agy, "agy-1".to_string()))
        );
        let agy_after = app
            .sessions
            .iter()
            .find(|s| s.session_id == "agy-1")
            .expect("orphan session should remain in-place");
        assert_eq!(agy_after.runtime_state, SessionRuntimeState::Orphan);
        assert_eq!(agy_after.state, "orphan");
        assert!(agy_after.is_current_dir);
        let msg = app.status_message.as_deref().unwrap_or("");
        assert!(
            msg.contains("orphan") || msg.contains("孤儿"),
            "status={msg}"
        );

        // Mark all 3 Codex sessions and press 'a':
        // visible order (Smart): agy-1 (cur), cx-run (300), cx-idle (250), cx-arch (200)
        app.session_selected = 1;
        app.handle_key(key(KeyCode::Char(' '))); // cx-run
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char(' '))); // cx-idle
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char(' '))); // cx-arch
        app.handle_key(key(KeyCode::Char('a')));

        assert_eq!(
            codex_archived.lock().unwrap().as_slice(),
            &["cx-idle", "cx-arch"]
        );
        let run_after = app
            .sessions
            .iter()
            .find(|s| s.session_id == "cx-run")
            .unwrap();
        assert_eq!(run_after.runtime_state, SessionRuntimeState::Running);
        let idle_after = app
            .sessions
            .iter()
            .find(|s| s.session_id == "cx-idle")
            .unwrap();
        assert_eq!(idle_after.state, "archived");
        assert_eq!(idle_after.runtime_state, SessionRuntimeState::Archived);
        let arch_after = app
            .sessions
            .iter()
            .find(|s| s.session_id == "cx-arch")
            .unwrap();
        assert_eq!(arch_after.state, "active");
        assert_ne!(arch_after.runtime_state, SessionRuntimeState::Archived);
        let arch_msg = app.status_message.as_deref().unwrap_or("");
        assert!(
            arch_msg.contains("运行") && arch_msg.contains("1"),
            "status={arch_msg}"
        );
    }

    #[test]
    fn test_tui_execute_deletes_groups_by_provider_preserving_order() {
        let codex = MockProvider::new(ProviderKind::Codex, codex_caps(), PathBuf::from("/tmp/c"));
        let agy = MockProvider::new(
            ProviderKind::Agy,
            ProviderCapabilities {
                can_archive: false,
                can_delete_official: true,
                can_delete_local: true,
                can_resume: true,
                can_purge_project: false,
            },
            PathBuf::from("/tmp/a"),
        );
        let codex_batches = Arc::clone(&codex.delete_batches);
        let agy_batches = Arc::clone(&agy.delete_batches);

        let s1 = make_session(ProviderKind::Codex, "c1", 400, Some(10), "c1", "/a");
        let mut s2 = make_session(ProviderKind::Agy, "a1", 300, Some(10), "a1", "/a");
        s2.has_official_delete = true;
        s2.has_local_delete = false;
        let s3 = make_session(ProviderKind::Codex, "c2", 200, Some(10), "c2", "/a");

        let mut app = TuiApp::new(
            vec![Box::new(codex), Box::new(agy)],
            vec![s1, s2, s3],
            false,
            None,
            None,
            String::new(),
        );
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('d')));
        app.handle_key(key(KeyCode::Char('y')));

        assert_eq!(
            codex_batches.lock().unwrap().as_slice(),
            &[vec!["c1".to_string(), "c2".to_string()]]
        );
        assert_eq!(
            agy_batches.lock().unwrap().as_slice(),
            &[vec!["a1".to_string()]]
        );
        assert!(app.sessions.is_empty());
    }

    #[test]
    fn test_tui_ctrl_r_refresh_purity_and_directory_filter_retention() {
        let tmp = TempDir::new().unwrap();
        let dir_filter = tmp.path().join("filter-dir");
        let launch_cwd = tmp.path().join("launch-cwd");
        fs::create_dir_all(&dir_filter).unwrap();
        fs::create_dir_all(&launch_cwd).unwrap();

        let dir_filter_str = dir_filter.to_string_lossy().into_owned();
        let launch_cwd_str = launch_cwd.to_string_lossy().into_owned();

        let codex = MockProvider::new(ProviderKind::Codex, codex_caps(), tmp.path().join("codex"));
        let agy = MockProvider::new(ProviderKind::Agy, agy_caps(), tmp.path().join("agy"));
        let codex_discover_calls = Arc::clone(&codex.discover_calls);
        let agy_discover_calls = Arc::clone(&agy.discover_calls);
        let codex_discovered = Arc::clone(&codex.discovered_sessions);
        let agy_discovered = Arc::clone(&agy.discovered_sessions);

        let initial = vec![
            make_session(
                ProviderKind::Codex,
                "c-old",
                300,
                Some(10),
                "old",
                &dir_filter_str,
            ),
            make_session(
                ProviderKind::Codex,
                "c-track",
                100,
                Some(10),
                "track",
                &launch_cwd_str,
            ),
            make_session(
                ProviderKind::Agy,
                "a-keep",
                200,
                Some(10),
                "agy",
                &dir_filter_str,
            ),
        ];

        let mut app = TuiApp::new(
            vec![Box::new(codex), Box::new(agy)],
            initial,
            false,
            Some(dir_filter.clone()),
            Some(launch_cwd.clone()),
            String::new(),
        );

        // Ctrl+R in Sessions sets pending_refresh without triggering resume
        app.handle_key(ctrl_key('r'));
        assert_eq!(app.pending_refresh, Some(RefreshTarget::All));
        assert!(app.pending_resume.is_none());
        app.pending_refresh = None;

        // Ctrl+R while search_active does NOT type 'r' into search_input
        app.handle_key(key(KeyCode::Char('/')));
        assert!(app.search_active);
        app.handle_key(ctrl_key('r'));
        assert!(app.search_input.is_empty());
        app.handle_key(key(KeyCode::Esc));

        // Seed stale + valid marked keys, data_advice_cache, and cursor on "c-track"
        app.marked
            .insert((ProviderKind::Codex, "stale-id".to_string()));
        app.marked
            .insert((ProviderKind::Codex, "c-track".to_string()));
        app.data_advice_cache.insert(0, vec!["cached".to_string()]);
        let track_pos = app
            .visible_sessions()
            .iter()
            .position(|s| s.session_id == "c-track")
            .unwrap();
        app.session_selected = track_pos;

        // Refresh returns c-track with newer timestamp and different order; c-old disappears
        *codex_discovered.lock().unwrap() = vec![
            make_session(
                ProviderKind::Codex,
                "c-new",
                500,
                Some(10),
                "new",
                &dir_filter_str,
            ),
            make_session(
                ProviderKind::Codex,
                "c-track",
                600,
                Some(10),
                "track",
                &launch_cwd_str,
            ),
        ];
        *agy_discovered.lock().unwrap() = vec![make_session(
            ProviderKind::Agy,
            "a-keep",
            200,
            Some(10),
            "agy",
            &dir_filter_str,
        )];

        app.execute_refresh(RefreshTarget::All);

        assert_eq!(
            codex_discover_calls.lock().unwrap().as_slice(),
            &[Some(dir_filter.clone())]
        );
        assert_eq!(
            agy_discover_calls.lock().unwrap().as_slice(),
            &[Some(dir_filter.clone())]
        );
        assert!(app.data_advice_cache.is_empty());
        assert!(
            !app.marked
                .contains(&(ProviderKind::Codex, "stale-id".to_string()))
        );
        assert!(
            app.marked
                .contains(&(ProviderKind::Codex, "c-track".to_string()))
        );

        let track_refreshed = app
            .sessions
            .iter()
            .find(|s| s.session_id == "c-track")
            .unwrap();
        assert!(track_refreshed.is_current_dir);

        let visible_after = app.visible_sessions();
        assert_eq!(visible_after[app.session_selected].session_id, "c-track");

        // Single provider refresh only replaces that provider
        *codex_discovered.lock().unwrap() = vec![make_session(
            ProviderKind::Codex,
            "c-single",
            700,
            Some(10),
            "single",
            &launch_cwd_str,
        )];
        app.execute_refresh(RefreshTarget::Single(ProviderKind::Codex));
        assert!(app.sessions.iter().any(|s| s.session_id == "a-keep"));
        assert!(app.sessions.iter().any(|s| s.session_id == "c-single"));
        assert!(!app.sessions.iter().any(|s| s.session_id == "c-new"));
    }

    #[test]
    fn test_tui_render_80x24_layout_and_detail_footer() {
        use ratatui::backend::TestBackend;

        let mut codex = MockProvider::new(
            ProviderKind::Codex,
            codex_caps(),
            PathBuf::from("/tmp/codex"),
        );
        codex.preview_messages = vec![
            PreviewMessage {
                role: "用户".to_string(),
                text: "这是一条较长的用户消息用于测试 80x24 详情弹窗渲染是否完整".to_string(),
            },
            PreviewMessage {
                role: "助手".to_string(),
                text: "这是助手的回复内容，用于验证底部操作栏不会在 80x24 终端下被裁切".to_string(),
            },
        ];

        let mut cur = make_session(
            ProviderKind::Codex,
            "cur-1",
            400,
            Some(4096),
            "Current dir task",
            "/tmp/workspace/codu",
        );
        cur.is_current_dir = true;
        let other = make_session(
            ProviderKind::Codex,
            "other-1",
            300,
            Some(1024),
            "Other task",
            "/tmp/workspace/other",
        );

        let mut app = TuiApp::new(
            vec![Box::new(codex)],
            vec![cur, other],
            false,
            None,
            None,
            String::new(),
        );

        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();

        let main_rendered = buffer_text(terminal.backend().buffer());
        assert!(main_rendered.contains("STATUS"), "main={main_rendered}");
        assert!(main_rendered.contains("DEL"), "main={main_rendered}");
        assert!(main_rendered.contains("CWD"), "main={main_rendered}");
        assert!(main_rendered.contains("@ Current"), "main={main_rendered}");

        // Open SessionDetail on 80x24 and verify footer is not clipped
        app.handle_key(key(KeyCode::Enter));
        assert!(matches!(app.overlay, Some(Overlay::SessionDetail { .. })));
        terminal.draw(|frame| app.render(frame)).unwrap();
        let detail_rendered = buffer_text(terminal.backend().buffer());
        assert!(
            detail_rendered.contains("r 恢复"),
            "detail={detail_rendered}"
        );
        assert!(
            detail_rendered.contains("d 删除"),
            "detail={detail_rendered}"
        );
        assert!(detail_rendered.contains("Esc"), "detail={detail_rendered}");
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
        let mut app = TuiApp::new(
            vec![Box::new(codex), Box::new(agy)],
            sessions,
            false,
            None,
            None,
            String::new(),
        );

        // Mark both sessions
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char(' ')));
        assert_eq!(app.marked.len(), 2);

        // Press d -> official confirm with 1 target and 1 skipped_needs_local
        app.handle_key(key(KeyCode::Char('d')));
        match &app.overlay {
            Some(Overlay::ConfirmDeleteOfficial {
                targets,
                skipped_running,
                skipped_needs_local,
                skipped_unavailable,
                ..
            }) => {
                assert_eq!(targets.len(), 1);
                assert_eq!(targets[0].session_id, "c1");
                assert_eq!(*skipped_running, 0);
                assert_eq!(*skipped_needs_local, 1);
                assert_eq!(*skipped_unavailable, 0);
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
        let mut app = TuiApp::new(
            vec![Box::new(codex), Box::new(agy)],
            sessions,
            true,
            None,
            None,
            String::new(),
        );

        // First delete codex session with 'A' (sets delete_confirm_all = true)
        app.handle_key(key(KeyCode::Char('d')));
        assert!(matches!(
            app.overlay,
            Some(Overlay::ConfirmDeleteOfficial { .. })
        ));
        app.handle_key(key(KeyCode::Char('A')));
        assert!(app.delete_confirm_all);
        assert_eq!(codex_deleted.lock().unwrap().as_slice(), &["c1"]);

        // Now press 'd' on the remaining agy session -> MUST open ConfirmDeleteStrict
        app.handle_key(key(KeyCode::Char('d')));
        assert!(matches!(
            app.overlay,
            Some(Overlay::ConfirmDeleteStrict { .. })
        ));

        // Pressing 'A' MUST NOT confirm or close modal
        app.handle_key(key(KeyCode::Char('A')));
        assert!(matches!(
            app.overlay,
            Some(Overlay::ConfirmDeleteStrict { .. })
        ));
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
        let mut claude =
            MockProvider::new(ProviderKind::Claude, claude_caps(), claude_root.clone());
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

        let mut app = TuiApp::new(
            vec![Box::new(codex), Box::new(claude)],
            sessions,
            false,
            None,
            None,
            String::new(),
        );
        app.marked
            .insert((ProviderKind::Claude, "cl-match".to_string()));
        app.marked
            .insert((ProviderKind::Claude, "cl-other".to_string()));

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
            &[(proj_str.clone(), true), (proj_str.clone(), false)]
        );

        let remaining_ids: Vec<&str> = app.sessions.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(remaining_ids, vec!["cl-other", "cx-same-cwd"]);
        assert!(
            !app.marked
                .contains(&(ProviderKind::Claude, "cl-match".to_string()))
        );
        assert!(
            app.marked
                .contains(&(ProviderKind::Claude, "cl-other".to_string()))
        );

        // Verify Running Claude session blocks purge before calling purge_project
        let mut running_claude = make_session(
            ProviderKind::Claude,
            "cl-running",
            400,
            Some(100),
            "running claude",
            &proj_str,
        );
        running_claude.runtime_state = SessionRuntimeState::Running;
        app.sessions.push(running_claude);
        app.handle_key(key(KeyCode::Char('d')));
        assert!(app.overlay.is_none());
        let block_msg = app.status_message.as_deref().unwrap_or("");
        assert!(
            block_msg.contains("运行") && block_msg.contains("purge"),
            "msg={block_msg}"
        );
        assert_eq!(purge_calls.lock().unwrap().len(), 2);

        // Verify Data -> "会话" resets quick_filter and clears session_query
        app.quick_filter = QuickFilter::Running;
        app.session_query = "stale-query".to_string();
        app.navigate_data_parent();
        app.handle_key(key(KeyCode::Char('d')));
        assert_eq!(app.view, ActiveView::Sessions);
        assert_eq!(app.quick_filter, QuickFilter::All);
        assert!(app.session_query.is_empty());
        assert_eq!(app.source_filter, Some(ProviderKind::Claude));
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
            None,
            None,
            String::new(),
        );

        let req_missing = app
            .build_resume_request(&missing_session)
            .expect("resume request should succeed even when cwd is missing");
        assert_eq!(req_missing.source, ProviderKind::Codex);
        assert_eq!(req_missing.session_id, "s-missing");
        assert_eq!(req_missing.command, vec!["codex", "resume", "s-missing"]);
        assert_eq!(req_missing.cwd, None);

        let req_existing = app
            .build_resume_request(&existing_session)
            .expect("resume request should succeed for existing cwd");
        assert_eq!(req_existing.source, ProviderKind::Codex);
        assert_eq!(req_existing.session_id, "s-existing");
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
        let mut app = TuiApp::new(providers, sessions, true, None, None, String::new());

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

        let mut app = TuiApp::new(
            vec![Box::new(provider)],
            Vec::new(),
            false,
            None,
            None,
            String::new(),
        );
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

        let mut app = TuiApp::new(providers, vec![session], false, None, None, String::new());
        app.handle_key(key(KeyCode::Char('a')));

        assert_eq!(app.sessions[0].state, "archived");
        assert_eq!(app.sessions[0].runtime_state, SessionRuntimeState::Archived);
        assert_eq!(app.sessions[0].path, None);
        assert_eq!(app.sessions[0].size_bytes, None);
        assert_eq!(
            app.sessions[0].size_error.as_deref(),
            Some("归档状态已变更，文件路径待刷新")
        );
    }

    #[test]
    fn test_tui_sort_anchoring_modifier_guard_and_zero_count_omission() {
        // 1) Sort cursor anchoring in Sessions view and Data view
        let mut codex =
            MockProvider::new(ProviderKind::Codex, codex_caps(), PathBuf::from("/tmp/c"));
        let mut s_fail = make_session(ProviderKind::Codex, "c-fail", 300, Some(100), "Zeta", "/z");
        let s_mid = make_session(ProviderKind::Codex, "c-mid", 200, Some(500), "Alpha", "/a");
        let s_low = make_session(ProviderKind::Codex, "c-low", 100, Some(50), "Middle", "/m");
        s_fail.runtime_state = SessionRuntimeState::Idle;

        codex
            .delete_overrides
            .lock()
            .unwrap()
            .insert("c-fail".to_string(), ActionResult::err("server rejected"));

        let now = Utc.timestamp_opt(100, 0).single().unwrap();
        codex.data_map.insert(
            PathBuf::from("/tmp/c"),
            vec![
                DataEntry {
                    source: ProviderKind::Codex,
                    path: PathBuf::from("/tmp/c/big"),
                    kind: "目录",
                    size_bytes: 900,
                    updated: now,
                    description: String::new(),
                    impact: String::new(),
                    basis: String::new(),
                    action: "只读".to_string(),
                    complete: true,
                    purge_target: None,
                },
                DataEntry {
                    source: ProviderKind::Codex,
                    path: PathBuf::from("/tmp/c/alpha"),
                    kind: "文件",
                    size_bytes: 100,
                    updated: now,
                    description: String::new(),
                    impact: String::new(),
                    basis: String::new(),
                    action: "只读".to_string(),
                    complete: true,
                    purge_target: None,
                },
            ],
        );

        let mut app = TuiApp::new(
            vec![Box::new(codex)],
            vec![s_fail, s_mid, s_low],
            false,
            None,
            None,
            String::new(),
        );
        // Select c-mid (index 1 under Smart desc)
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(
            app.visible_sessions()[app.session_selected].session_id,
            "c-mid"
        );

        // Sort by Title desc ('5'), reverse ('o'), next sort ('>'), size ('3'): cursor stays anchored on c-mid!
        for k in [
            key(KeyCode::Char('5')),
            key(KeyCode::Char('o')),
            key(KeyCode::Char('>')),
            key(KeyCode::Char('3')),
        ] {
            app.handle_key(k);
            assert_eq!(
                app.visible_sessions()[app.session_selected].session_id,
                "c-mid"
            );
        }

        // Data sort cursor anchoring
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(
            app.visible_data_entries()[app.data_selected].path,
            PathBuf::from("/tmp/c/big")
        );
        app.handle_key(key(KeyCode::Char('1'))); // Name desc: big before alpha
        app.handle_key(key(KeyCode::Char('o'))); // Name asc: alpha before big -> big moves to index 1
        assert_eq!(app.data_selected, 1);
        assert_eq!(
            app.visible_data_entries()[app.data_selected].path,
            PathBuf::from("/tmp/c/big")
        );
        app.handle_key(key(KeyCode::Tab));

        // 2) Alt / Super modifier keys must be ignored on single-char commands & overlays & search
        app.session_selected = 0; // select c-fail (largest size: c-mid=500, c-fail=100, c-low=50 -> select c-fail at idx 1)
        let fail_pos = app
            .visible_sessions()
            .iter()
            .position(|s| s.session_id == "c-fail")
            .unwrap();
        app.session_selected = fail_pos;

        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::ALT));
        assert!(app.overlay.is_none(), "Alt+d must not open delete confirm");
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::SUPER));
        assert!(
            app.overlay.is_none(),
            "Super+d must not open delete confirm"
        );
        app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::ALT));
        assert!(!app.should_quit, "Alt+q must not quit");
        app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::ALT));
        assert!(!app.search_active, "Alt+/ must not activate search");

        app.handle_key(key(KeyCode::Char('/')));
        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT));
        assert!(
            app.search_input.is_empty(),
            "Alt+x must not insert into search input"
        );
        app.handle_key(key(KeyCode::Esc));

        // Re-select c-fail (Esc in search resets cursor to 0) and open ConfirmDeleteOfficial
        let fail_pos_after = app
            .visible_sessions()
            .iter()
            .position(|s| s.session_id == "c-fail")
            .unwrap();
        app.session_selected = fail_pos_after;
        app.handle_key(key(KeyCode::Char('d')));
        assert!(matches!(
            app.overlay,
            Some(Overlay::ConfirmDeleteOfficial { .. })
        ));
        app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::ALT));
        assert!(matches!(
            app.overlay,
            Some(Overlay::ConfirmDeleteOfficial { .. })
        ));

        // 3) Confirm with 'y': delete fails -> status message omits "已删除 0 个会话"
        app.handle_key(key(KeyCode::Char('y')));
        let del_status = app.status_message.as_deref().unwrap_or("");
        assert!(!del_status.contains("已删除 0 个"), "status={del_status}");
        assert!(del_status.contains("失败 1 个"), "status={del_status}");

        // Archive failure -> status message omits "已归档/恢复 0 个会话"
        let running_codex = {
            let mut s = make_session(
                ProviderKind::Codex,
                "c-arch-fail",
                400,
                Some(10),
                "arch",
                "/a",
            );
            s.runtime_state = SessionRuntimeState::Idle;
            s
        };
        let mut agy_like_codex = MockProvider::new(
            ProviderKind::Codex,
            ProviderCapabilities {
                can_archive: true,
                ..codex_caps()
            },
            PathBuf::from("/tmp/c"),
        );
        // MockProvider::toggle_archive only fails if !can_archive or Running; use Running? No, Running is skipped before calling toggle_archive.
        // Instead verify via a provider whose capability says can_archive=true but toggle_archive returns err:
        struct FailingArchiveProvider(MockProvider);
        impl Provider for FailingArchiveProvider {
            fn kind(&self) -> ProviderKind {
                self.0.kind()
            }
            fn label(&self) -> &'static str {
                self.0.label()
            }
            fn capabilities(&self) -> ProviderCapabilities {
                self.0.capabilities()
            }
            fn root_dir(&self) -> PathBuf {
                self.0.root_dir()
            }
            fn discover_sessions(&self, d: Option<&Path>, p: &dyn Fn(String)) -> DiscoveryResult {
                self.0.discover_sessions(d, p)
            }
            fn delete_session(&self, s: &Session, a: bool) -> ActionResult {
                self.0.delete_session(s, a)
            }
            fn toggle_archive(&self, _s: &Session) -> ActionResult {
                ActionResult::err("archive boom")
            }
            fn resume_command(&self, s: &Session) -> Result<Vec<String>, String> {
                self.0.resume_command(s)
            }
            fn list_data_entries(&self, d: &Path) -> io::Result<Vec<DataEntry>> {
                self.0.list_data_entries(d)
            }
            fn data_advice(&self, e: &[DataEntry]) -> Vec<String> {
                self.0.data_advice(e)
            }
            fn purge_project(&self, dir: &Path, t: &str, dry: bool) -> ActionResult {
                self.0.purge_project(dir, t, dry)
            }
        }
        agy_like_codex.kind = ProviderKind::Codex;
        let mut app_arch = TuiApp::new(
            vec![Box::new(FailingArchiveProvider(agy_like_codex))],
            vec![running_codex],
            false,
            None,
            None,
            String::new(),
        );
        app_arch.handle_key(key(KeyCode::Char('a')));
        let arch_status = app_arch.status_message.as_deref().unwrap_or("");
        assert!(
            !arch_status.contains("已归档/恢复 0 个"),
            "status={arch_status}"
        );
        assert!(arch_status.contains("失败 1 个"), "status={arch_status}");
    }

    #[test]
    fn test_tui_session_detail_wrapped_rows_80x24_strict_preview_order_and_purge_ghost() {
        use ratatui::backend::TestBackend;

        // 1a) Moderate wrapped metadata (13-14 visual rows on 80x24 without compacting):
        //     wrapped row accounting must shrink `avail_rows` so LATEST_VISIBLE_TURN is not pushed off-screen.
        let mut codex =
            MockProvider::new(ProviderKind::Codex, codex_caps(), PathBuf::from("/tmp/c"));
        codex.preview_messages = vec![
            PreviewMessage {
                role: "用户".to_string(),
                text: "First prompt".to_string(),
            },
            PreviewMessage {
                role: "助手".to_string(),
                text: "Turn 2".to_string(),
            },
            PreviewMessage {
                role: "用户".to_string(),
                text: "Turn 3".to_string(),
            },
            PreviewMessage {
                role: "助手".to_string(),
                text: "Turn 4".to_string(),
            },
            PreviewMessage {
                role: "用户".to_string(),
                text: "Turn 5".to_string(),
            },
            PreviewMessage {
                role: "助手".to_string(),
                text: "LATEST_VISIBLE_TURN".to_string(),
            },
        ];
        let mut wrap_sess = make_session(
            ProviderKind::Codex,
            "wrap-detail-id",
            400,
            Some(1024),
            "这是一个跨行显示的会话标题用于验证在80x24终端下精确换行行数计算不会把最新预览挤出视图",
            "/Users/someone/workspace/nested/project/directory/name",
        );
        wrap_sess.path = Some(PathBuf::from("/tmp/codex/sessions/2026/rollout-wrap.jsonl"));

        let mut app = TuiApp::new(
            vec![Box::new(codex)],
            vec![wrap_sess],
            false,
            None,
            None,
            String::new(),
        );
        app.handle_key(key(KeyCode::Enter));
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        let detail = buffer_text(terminal.backend().buffer());
        assert!(
            detail.contains("LATEST_VISIBLE_TURN"),
            "wrapped metadata must not push latest preview off 80x24: {detail}"
        );
        assert!(detail.contains("r 恢复"), "detail={detail}");

        // 1b) Extreme huge metadata (> body_h) compacts long fields so LATEST_VISIBLE_TURN + footer still fit on 80x24
        if let Some(Overlay::SessionDetail {
            ref mut session, ..
        }) = app.overlay
        {
            session.title = "极长会话标题".repeat(15);
            session.cwd =
                "/Users/someone/very/long/nested/project/directory/path/for/wrapping/test"
                    .to_string();
            session.path = Some(PathBuf::from(
                "/Users/someone/.codex/sessions/2026/12/14/very-long-rollout-filename-for-wrap-check.jsonl",
            ));
            session.size_error = Some(
                "这是一段非常长的大小说明文字用于触发多行自动换行从而验证视觉行数计算".to_string(),
            );
        }
        terminal.draw(|frame| app.render(frame)).unwrap();
        let huge_detail = buffer_text(terminal.backend().buffer());
        assert!(
            huge_detail.contains("LATEST_VISIBLE_TURN"),
            "extreme wrapped metadata must still leave room for latest preview on 80x24: {huge_detail}"
        );
        assert!(huge_detail.contains("r 恢复"), "huge_detail={huge_detail}");

        // 2) ConfirmDeleteStrict lists local_targets BEFORE official_targets in preview
        let official_many: Vec<Session> = (0..4)
            .map(|i| {
                make_session(
                    ProviderKind::Codex,
                    &format!("off-{i}"),
                    100,
                    Some(10),
                    &format!("Official-{i}"),
                    "/a",
                )
            })
            .collect();
        let local_target = make_session(
            ProviderKind::Claude,
            "loc-0",
            100,
            Some(10),
            "LocalHighRisk",
            "/b",
        );
        app.overlay = Some(Overlay::ConfirmDeleteStrict {
            official_targets: official_many,
            local_targets: vec![local_target],
            unknown_count: 0,
            hidden_count: 0,
            skipped_dsh: 0,
            skipped_running: 0,
            skipped_needs_local: 0,
            skipped_unavailable: 0,
            size_summary: "50B".to_string(),
        });
        terminal.draw(|frame| app.render(frame)).unwrap();
        let strict_rendered = buffer_text(terminal.backend().buffer());
        assert!(
            strict_rendered.contains("LocalHighRisk"),
            "local_targets must appear first in strict 4-line preview: {strict_rendered}"
        );

        // 3) execute_purge prunes empty-cwd Claude sessions under purged proj_dir and requests Claude refresh
        let tmp = TempDir::new().unwrap();
        let claude_root = tmp.path().join("claude");
        let proj_dir = claude_root.join("projects").join("-tmp-demo");
        fs::create_dir_all(&proj_dir).unwrap();
        let ghost_path = proj_dir.join("ghost.jsonl");
        fs::write(&ghost_path, b"{}").unwrap();

        let claude = MockProvider::new(ProviderKind::Claude, claude_caps(), claude_root);
        let mut ghost_sess =
            make_session(ProviderKind::Claude, "ghost-1", 100, Some(10), "ghost", "");
        ghost_sess.path = Some(ghost_path);
        let mut purge_app = TuiApp::new(
            vec![Box::new(claude)],
            vec![ghost_sess],
            false,
            None,
            None,
            String::new(),
        );
        purge_app.execute_purge(0, &proj_dir, "/tmp/demo");
        assert!(purge_app.sessions.is_empty());
        assert_eq!(
            purge_app.pending_refresh,
            Some(RefreshTarget::Single(ProviderKind::Claude))
        );

        // 4) build_resume_request rejects relative cwd "." and forwards provider.resume_env()
        let rel_sess = make_session(ProviderKind::Claude, "rel-1", 100, Some(10), "rel", ".");
        let req = purge_app.build_resume_request(&rel_sess).unwrap();
        assert_eq!(req.cwd, None);

        let codex_tmp = TempDir::new().unwrap();
        let codex_real = crate::providers::CodexProvider::with_config(
            codex_tmp.path().to_path_buf(),
            Some(PathBuf::from("/usr/local/bin/codex")),
            Duration::from_secs(5),
        );
        let cx_sess = make_session(ProviderKind::Codex, "cx-env", 100, Some(10), "cx", "");
        let env_app = TuiApp::new(
            vec![Box::new(codex_real)],
            vec![cx_sess.clone()],
            false,
            None,
            None,
            String::new(),
        );
        let cx_req = env_app.build_resume_request(&cx_sess).unwrap();
        assert_eq!(
            cx_req.env,
            vec![("CODEX_HOME".to_string(), codex_tmp.path().to_path_buf())]
        );

        // 5) trigger_archive preserves is_current_dir when updated_session is Some(u)
        struct UpdatedArchiveProvider(MockProvider);
        impl Provider for UpdatedArchiveProvider {
            fn kind(&self) -> ProviderKind {
                self.0.kind()
            }
            fn label(&self) -> &'static str {
                self.0.label()
            }
            fn capabilities(&self) -> ProviderCapabilities {
                self.0.capabilities()
            }
            fn root_dir(&self) -> PathBuf {
                self.0.root_dir()
            }
            fn discover_sessions(&self, d: Option<&Path>, p: &dyn Fn(String)) -> DiscoveryResult {
                self.0.discover_sessions(d, p)
            }
            fn delete_session(&self, s: &Session, a: bool) -> ActionResult {
                self.0.delete_session(s, a)
            }
            fn toggle_archive(&self, s: &Session) -> ActionResult {
                let mut u = s.clone();
                u.state = "archived".to_string();
                u.status = "archived".to_string();
                u.runtime_state = SessionRuntimeState::Archived;
                u.is_current_dir = false;
                ActionResult::ok_updated("archived", u)
            }
            fn resume_command(&self, s: &Session) -> Result<Vec<String>, String> {
                self.0.resume_command(s)
            }
            fn list_data_entries(&self, d: &Path) -> io::Result<Vec<DataEntry>> {
                self.0.list_data_entries(d)
            }
            fn data_advice(&self, e: &[DataEntry]) -> Vec<String> {
                self.0.data_advice(e)
            }
            fn purge_project(&self, dir: &Path, t: &str, dry: bool) -> ActionResult {
                self.0.purge_project(dir, t, dry)
            }
        }
        let mut cur_cx = make_session(ProviderKind::Codex, "cx-cur", 100, Some(10), "cur", "/proj");
        cur_cx.is_current_dir = true;
        let mut arch_cur_app = TuiApp::new(
            vec![Box::new(UpdatedArchiveProvider(MockProvider::new(
                ProviderKind::Codex,
                codex_caps(),
                PathBuf::from("/tmp/c"),
            )))],
            vec![cur_cx],
            false,
            None,
            None,
            String::new(),
        );
        arch_cur_app.handle_key(key(KeyCode::Char('a')));
        assert_eq!(
            arch_cur_app.sessions[0].runtime_state,
            SessionRuntimeState::Archived
        );
        assert!(arch_cur_app.sessions[0].is_current_dir);
    }

    #[test]
    fn test_tui_data_ctrl_r_error_preservation_purge_error_and_symlinked_root_size() {
        use std::sync::atomic::{AtomicBool, Ordering};

        // 1) Ctrl+R in Data view preserves list_data_entries error and sets success message only on Ok(()).
        struct ToggleFailListProvider {
            inner: MockProvider,
            fail_list: Arc<AtomicBool>,
        }
        impl Provider for ToggleFailListProvider {
            fn kind(&self) -> ProviderKind {
                self.inner.kind()
            }
            fn label(&self) -> &'static str {
                self.inner.label()
            }
            fn capabilities(&self) -> ProviderCapabilities {
                self.inner.capabilities()
            }
            fn root_dir(&self) -> PathBuf {
                self.inner.root_dir()
            }
            fn discover_sessions(&self, d: Option<&Path>, p: &dyn Fn(String)) -> DiscoveryResult {
                self.inner.discover_sessions(d, p)
            }
            fn delete_session(&self, s: &Session, a: bool) -> ActionResult {
                self.inner.delete_session(s, a)
            }
            fn toggle_archive(&self, s: &Session) -> ActionResult {
                self.inner.toggle_archive(s)
            }
            fn resume_command(&self, s: &Session) -> Result<Vec<String>, String> {
                self.inner.resume_command(s)
            }
            fn list_data_entries(&self, d: &Path) -> io::Result<Vec<DataEntry>> {
                if self.fail_list.load(Ordering::SeqCst) {
                    Err(io::Error::other("permission denied test"))
                } else {
                    self.inner.list_data_entries(d)
                }
            }
            fn data_advice(&self, e: &[DataEntry]) -> Vec<String> {
                self.inner.data_advice(e)
            }
            fn purge_project(&self, dir: &Path, t: &str, dry: bool) -> ActionResult {
                self.inner.purge_project(dir, t, dry)
            }
        }

        let tmp = TempDir::new().unwrap();
        let real_root = tmp.path().join("real_claude");
        fs::create_dir_all(&real_root).unwrap();
        fs::write(real_root.join("payload.bin"), vec![0x42u8; 32 * 1024]).unwrap();

        #[cfg(unix)]
        let exposed_root = {
            let link_root = tmp.path().join("link_claude");
            std::os::unix::fs::symlink(&real_root, &link_root).unwrap();
            link_root
        };
        #[cfg(not(unix))]
        let exposed_root = real_root.clone();

        let fail_flag = Arc::new(AtomicBool::new(false));
        let mock = MockProvider::new(ProviderKind::Claude, claude_caps(), exposed_root.clone());
        let missing_codex = MockProvider::new(
            ProviderKind::Codex,
            codex_caps(),
            tmp.path().join("missing_codex"),
        );
        let mut app = TuiApp::new(
            vec![
                Box::new(ToggleFailListProvider {
                    inner: mock,
                    fail_list: Arc::clone(&fail_flag),
                }),
                Box::new(missing_codex),
            ],
            Vec::new(),
            false,
            None,
            None,
            String::new(),
        );

        // Symlinked virtual root must report target directory size (not 0B for symlink inode).
        assert!(app.refresh_data_view().is_ok());
        assert_eq!(app.virtual_roots.len(), 2);
        let claude_root_entry = app
            .virtual_roots
            .iter()
            .find(|r| r.source == ProviderKind::Claude)
            .unwrap();
        let (expected_size, expected_ok) = data_size(&real_root, &mut HashSet::new());
        assert!(expected_ok);
        assert!(expected_size > 0);
        assert_eq!(claude_root_entry.size_bytes, expected_size);
        assert_eq!(claude_root_entry.status, "根目录");

        // Enter provider root and verify Ctrl+R shows success when Ok(()).
        app.view = ActiveView::Data;
        app.data_provider_idx = Some(0);
        app.data_dir = Some(exposed_root);
        let ctrl_r = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL);
        app.handle_key(ctrl_r);
        assert_eq!(app.status_message.as_deref(), Some("已刷新数据目录"));

        // When list_data_entries fails, Ctrl+R must preserve the error instead of overwriting it.
        fail_flag.store(true, Ordering::SeqCst);
        app.handle_key(ctrl_r);
        let err_status = app.status_message.as_deref().unwrap_or("");
        assert!(
            err_status.contains("读取目录失败") && err_status.contains("permission denied test"),
            "Ctrl+R must preserve refresh_data_view error, got: {err_status}"
        );
        assert!(!err_status.contains("已刷新数据目录"));

        // execute_purge appends refresh_data_view error when post-purge refresh fails.
        let proj_dir = real_root.join("projects").join("-tmp-p");
        fs::create_dir_all(&proj_dir).unwrap();
        app.execute_purge(0, &proj_dir, "/tmp/p");
        let purge_status = app.status_message.as_deref().unwrap_or("");
        assert!(purge_status.contains("已清理项目"), "status={purge_status}");
        assert!(
            purge_status.contains("读取目录失败")
                && purge_status.contains("permission denied test"),
            "execute_purge must append refresh error, got: {purge_status}"
        );
    }

    #[test]
    fn dsh_cursor_and_mixed_marks_cannot_inherit_automatic_confirmation() {
        let codex = MockProvider::new(
            ProviderKind::Codex,
            codex_caps(),
            PathBuf::from("/tmp/codex"),
        );
        let deleted = codex.deleted.clone();
        let archived = codex.archived.clone();
        let c = make_session(
            ProviderKind::Codex,
            "codex-target",
            100,
            Some(42),
            "other",
            "/work",
        );
        let d = make_session(
            ProviderKind::Dsh,
            "dsh-target",
            200,
            Some(300),
            "只读",
            "/work",
        );
        let mut app = TuiApp::new(
            vec![Box::new(codex)],
            vec![d.clone(), c.clone()],
            true,
            None,
            None,
            String::new(),
        );
        app.delete_confirm_all = true;
        app.marked.insert(c.key());
        app.session_query = "src:dsh".into();
        for ch in ['a', 'd'] {
            app.handle_key(key(KeyCode::Char(ch)));
            assert!(app.overlay.is_none());
            assert!(app.status_message.as_ref().unwrap().contains("只读"));
            assert!(deleted.lock().unwrap().is_empty() && archived.lock().unwrap().is_empty());
        }
        app.session_query = "src:dsh missing".into();
        app.handle_key(key(KeyCode::Char('a')));
        assert!(archived.lock().unwrap().is_empty());
        app.session_query.clear();
        app.session_selected = 1;
        app.marked.clear();
        app.marked.insert(d.key());
        app.handle_key(key(KeyCode::Char('d')));
        assert!(app.overlay.is_none() && deleted.lock().unwrap().is_empty());
        app.marked.insert(c.key());
        app.handle_key(key(KeyCode::Char('d')));
        let Some(Overlay::ConfirmDeleteStrict {
            official_targets,
            skipped_dsh,
            size_summary,
            ..
        }) = &app.overlay
        else {
            panic!("expected strict confirmation")
        };
        assert_eq!(*skipped_dsh, 1);
        assert_eq!(official_targets.len(), 1);
        assert_eq!(
            size_summary,
            &session_size_summary(std::slice::from_ref(&c))
        );
        app.handle_key(key(KeyCode::Char('A')));
        assert!(deleted.lock().unwrap().is_empty());
        app.handle_key(key(KeyCode::Char('y')));
        assert_eq!(*deleted.lock().unwrap(), vec!["codex-target"]);
        assert_eq!(app.sessions, vec![d]);
    }

    #[test]
    fn dsh_detail_copy_fallback_and_refresh_preserve_the_selected_id() {
        use crate::providers::DshProvider;
        use ratatui::backend::TestBackend;
        let dir = TempDir::new().unwrap();
        let p = DshProvider::with_home(dir.path().to_owned());
        let file = p
            .root_dir()
            .join("project/session-0123456789/session.v4.jsonl");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file,concat!(
            "{\"type\":\"session\",\"version\":4,\"id\":\"session-0123456789\",\"createdAt\":1234,\"isSeeded\":false,\"delegationDepth\":0}\n",
            "{\"type\":\"user/message\",\"data\":{\"source\":{\"kind\":\"user\"},\"content\":[{\"type\":\"text\",\"text\":\"CSV 导出\"}]}}\n"
        )).unwrap();
        let rows = p.discover_sessions(None, &|_| {}).sessions;
        assert_eq!(rows.len(), 1);
        let mut app = TuiApp::new(vec![Box::new(p)], rows, false, None, None, "src:dsh".into());
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|f| app.render(f)).unwrap();
        let screen = buffer_text(terminal.backend().buffer());
        for text in ["未探测", "只读", "复制 ID"] {
            assert!(screen.contains(text), "{screen}");
        }
        app.handle_key(key(KeyCode::Char('r')));
        assert!(app.pending_resume.is_none() && app.pending_copy.is_none());
        terminal.draw(|f| app.render(f)).unwrap();
        let detail = buffer_text(terminal.backend().buffer());
        for text in ["开场提问", "CSV 导出", "session-0123456789", "Esc 返回"] {
            assert!(detail.contains(text), "{detail}");
        }
        app.handle_key(key(KeyCode::Char('c')));
        let request = app.pending_copy.take().unwrap();
        app.finish_copy(&request, |id| {
            assert_eq!(id, "session-0123456789");
            true
        });
        assert!(app.status_message.as_ref().unwrap().contains("已复制"));
        app.handle_key(key(KeyCode::Esc));
        app.handle_key(key(KeyCode::Char('c')));
        let request = app.pending_copy.take().unwrap();
        app.finish_copy(&request, |_| false);
        assert!(app.status_message.as_ref().unwrap().contains("手动"));
        let mut narrow = Terminal::new(TestBackend::new(42, 12)).unwrap();
        app.handle_key(key(KeyCode::Down));
        narrow.draw(|f| app.render(f)).unwrap();
        assert!(buffer_text(narrow.backend().buffer()).contains("复制 ID"));
        app.handle_key(key(KeyCode::Esc));
        app.handle_key(key(KeyCode::Char('/')));
        app.handle_key(key(KeyCode::Char('c')));
        assert!(app.pending_copy.is_none());
        app.handle_key(key(KeyCode::Esc));
        fs::remove_file(file).unwrap();
        app.finish_copy(&request, |_| panic!("must not copy stale session"));
        app.execute_refresh(RefreshTarget::All);
        assert!(app.sessions.is_empty());
    }
}
