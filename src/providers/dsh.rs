//! Offline DeepSeek Harness discovery. Never boot a profile or write to DSH storage.
mod log;
#[cfg(test)]
mod tests;

use super::Provider;
use crate::fs_util::{
    canonical_directory, data_size, ensure_real_dir, expand_tilde, home_dir, human_size,
    normalize_text, open_regular_nofollow,
};
use crate::models::{
    ActionResult, DataEntry, DiscoveryResult, DshMetadata, PreviewMessage, ProviderCapabilities,
    ProviderKind, Session, SessionRuntimeState,
};
use chrono::{DateTime, Utc};
use log::{Failure, Log};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs::{self, Metadata};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

pub const READ_ONLY: &str = "DSH 当前只读，未执行操作";
pub const LOCATE: &str = "无法直接打开，请复制 ID 到 DSH 侧栏搜索";
pub const CHANGED: &str = "记录已变化或无法读取，请按 Ctrl+R 刷新";
const CACHE_LIMIT: u64 = 256 * 1024;

fn identity(meta: &Metadata) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
    }
}

fn cached_title(cache: Option<&Path>, log: &Log) -> Option<String> {
    let h = &log.header;
    if h.inherited()
        || !h
            .id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return None;
    }
    let path = cache?.join(format!("{}.json", h.id));
    let file = open_regular_nofollow(&path).ok()?;
    let mut bytes = Vec::new();
    file.take(CACHE_LIMIT + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > CACHE_LIMIT {
        return None;
    }
    let doc: Value = serde_json::from_slice(&bytes).ok()?;
    let record = &doc["record"];
    let key = &record["identity"];
    let title = &record["rows"]["title"];
    if doc["version"] != 7
        || key["formatVersion"] != 4
        || key["createdAt"] != h.created_at
        || key.get("cwd") != h.cwd.as_ref().map(|s| Value::String(s.clone())).as_ref()
        || key["isSeeded"] != false
        || key["inheritedEventCount"] != 0
        || title["ver"] != 1
    {
        return None;
    }
    let cleaned = normalize_text(title["val"].as_str()?);
    (!cleaned.is_empty()).then(|| cleaned.chars().take(512).collect())
}

#[derive(Default)]
struct Skips {
    unsupported: usize,
    invalid: usize,
    io: usize,
    conflicts: usize,
}
impl Skips {
    fn note(&self) -> Option<String> {
        let total = self.unsupported + self.invalid + self.io + self.conflicts;
        (total > 0).then(|| {
            format!(
                "跳过 {total} 项（不兼容 {}，无效 {}，不可读 {}，ID 冲突 {}）",
                self.unsupported, self.invalid, self.io, self.conflicts
            )
        })
    }
}

pub struct DshProvider {
    home: PathBuf,
}
impl DshProvider {
    #[cfg(test)]
    pub(crate) fn with_home(home: PathBuf) -> Self {
        Self { home }
    }

    pub fn from_env() -> Self {
        let home = std::env::var_os("DSH_HOME")
            .filter(|s| !s.is_empty())
            .map(|s| expand_tilde(Path::new(&s)))
            .or_else(|| home_dir().map(|h| h.join(".dsh")))
            .unwrap_or_default();
        let home = if !home.as_os_str().is_empty() && home.is_relative() {
            std::env::current_dir()
                .map(|dir| dir.join(&home))
                .unwrap_or(home)
        } else {
            home
        };
        Self { home }
    }

    fn root(&self) -> io::Result<PathBuf> {
        ensure_real_dir(&ensure_real_dir(&self.home)?.join("sessions"))
    }

    /// Check every component below the configured root on each traversal.
    fn checked_dir(&self, path: &Path) -> io::Result<PathBuf> {
        let mut actual = self.root()?;
        for part in path
            .strip_prefix(self.root_dir())
            .map_err(|_| io::ErrorKind::InvalidInput)?
            .components()
        {
            let Component::Normal(name) = part else {
                return Err(io::ErrorKind::InvalidInput.into());
            };
            actual = ensure_real_dir(&actual.join(name))?;
        }
        Ok(actual)
    }

    fn cache_dir(&self) -> Option<PathBuf> {
        let mut dir = ensure_real_dir(&self.home).ok()?;
        for part in ["storages", "session_projcache", "sessions"] {
            dir = ensure_real_dir(&dir.join(part)).ok()?;
        }
        Some(dir)
    }

    fn row(dir: &Path, log: Log, root_id: Option<(u64, u64)>, cache: Option<&Path>) -> Session {
        let title = cached_title(cache, &log);
        let mtime = log.meta.modified().ok().map(DateTime::<Utc>::from);
        let meta = DshMetadata {
            created: log.created,
            root_id,
            file_id: identity(&log.meta),
            seeded: log.header.inherited(),
            history: log.history,
            cached_title: title.is_some(),
            has_mtime: mtime.is_some(),
        };
        let id = log.header.id;
        let (bytes, complete) = data_size(dir, &mut HashSet::new());
        Session {
            source: ProviderKind::Dsh,
            dsh: Some(Arc::new(meta)),
            updated: mtime.unwrap_or(log.created),
            state: "local".into(),
            status: "unknown".into(),
            runtime_state: SessionRuntimeState::Unknown,
            can_resume: false,
            has_official_delete: false,
            has_local_delete: false,
            is_current_dir: false,
            title: title.unwrap_or_else(|| {
                format!(
                    "未命名 · {}",
                    id.chars()
                        .skip(id.chars().count().saturating_sub(8))
                        .collect::<String>()
                )
            }),
            session_id: id,
            size_bytes: complete.then_some(bytes),
            size_error: (!complete).then(|| "会话目录统计不完整".into()),
            cwd: log.header.cwd.unwrap_or_default(),
            path: Some(log.path),
        }
    }

    fn scan(
        &self,
        directory: Option<&Path>,
        progress: &dyn Fn(String),
    ) -> io::Result<DiscoveryResult> {
        let root = self.root()?;
        let root_id = identity(&fs::metadata(&root)?);
        let filter = directory.map(canonical_directory);
        let projects = match fs::read_dir(&root) {
            Ok(entries) => entries,
            Err(err) => {
                return Ok(DiscoveryResult {
                    sessions: vec![],
                    unreadable_root: root_id,
                    fallback_note: Some(format!("会话目录读取失败（{err}）")),
                });
            }
        };
        let cache = self.cache_dir();
        let mut skips = Skips::default();
        let mut rows = HashMap::new();
        let mut seen = HashSet::new();
        let mut conflicts = HashSet::new();
        for project in projects {
            let Ok(project) = project else {
                skips.io += 1;
                continue;
            };
            if project.file_type().is_ok_and(|t| t.is_file()) {
                continue;
            }
            let Ok(entries) = ensure_real_dir(&project.path()).and_then(fs::read_dir) else {
                skips.io += 1;
                continue;
            };
            for entry in entries {
                let Ok(entry) = entry else {
                    skips.io += 1;
                    continue;
                };
                if entry.file_type().is_ok_and(|t| t.is_file()) {
                    continue;
                }
                let Ok(dir) = ensure_real_dir(&entry.path()) else {
                    skips.io += 1;
                    continue;
                };
                let log = match Log::open(&dir) {
                    Ok(l) => l,
                    Err(Failure::Format) => {
                        skips.unsupported += 1;
                        continue;
                    }
                    Err(Failure::Invalid) => {
                        skips.invalid += 1;
                        continue;
                    }
                    Err(Failure::Io) => {
                        skips.io += 1;
                        continue;
                    }
                };
                let id = &log.header.id;
                if !seen.insert(id.clone()) {
                    rows.remove(id);
                    skips.conflicts += 1 + usize::from(conflicts.insert(id.clone()));
                    continue;
                }
                if let Some(filter) = &filter
                    && log
                        .header
                        .cwd
                        .as_ref()
                        .is_none_or(|p| canonical_directory(Path::new(p)) != *filter)
                {
                    continue;
                }
                rows.insert(id.clone(), Self::row(&dir, log, root_id, cache.as_deref()));
            }
        }
        if self.root()? != root || identity(&fs::metadata(&root)?) != root_id {
            return Err(io::Error::new(io::ErrorKind::InvalidData, CHANGED));
        }
        let mut sessions: Vec<_> = rows.into_values().collect();
        sessions.sort_by(|a, b| {
            b.updated
                .cmp(&a.updated)
                .then_with(|| a.session_id.cmp(&b.session_id))
        });
        progress(format!("已读取 {} 条 DSH 会话", sessions.len()));
        Ok(DiscoveryResult {
            sessions,
            unreadable_root: None,
            fallback_note: skips.note(),
        })
    }

    fn reopen(&self, s: &Session) -> Option<Log> {
        let m = s.dsh.as_ref()?;
        let path = s.path.as_deref()?;
        let dir = path.parent()?;
        let root = self.root().ok()?;
        if s.source != ProviderKind::Dsh
            || dir.parent()?.parent()? != root
            || identity(&fs::metadata(&root).ok()?) != m.root_id
        {
            return None;
        }
        ensure_real_dir(dir.parent()?).ok()?;
        ensure_real_dir(dir).ok()?;
        let log = Log::open(dir).ok()?;
        (log.path == path
            && log.header.id == s.session_id
            && log.created == m.created
            && log.header.cwd.as_deref().unwrap_or_default() == s.cwd
            && log.header.inherited() == m.seeded
            && identity(&log.meta) == m.file_id)
            .then_some(log)
    }
}

impl Provider for DshProvider {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Dsh
    }
    fn label(&self) -> &'static str {
        "DSH"
    }
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            can_archive: false,
            can_delete_official: false,
            can_delete_local: false,
            can_resume: false,
            can_purge_project: false,
        }
    }
    fn root_dir(&self) -> PathBuf {
        self.home.join("sessions")
    }
    fn data_root_is_safe(&self) -> bool {
        self.root().is_ok()
    }
    fn discover_sessions(
        &self,
        directory: Option<&Path>,
        progress: &dyn Fn(String),
    ) -> DiscoveryResult {
        self.scan(directory, progress)
            .unwrap_or_else(|err| DiscoveryResult {
                sessions: vec![],
                unreadable_root: None,
                fallback_note: Some(if err.kind() == io::ErrorKind::NotFound {
                    "未找到会话目录，请检查 DSH_HOME".into()
                } else {
                    format!("无法安全读取会话目录（{err}）")
                }),
            })
    }
    fn session_preview(&self, s: &Session, max_messages: usize) -> Vec<PreviewMessage> {
        if max_messages == 0 {
            return vec![];
        }
        let (role, text) = match self.reopen(s) {
            None => ("提示", CHANGED.to_owned()),
            Some(log) if log.header.inherited() => {
                ("提示", "继承或子会话的开场边界不明，已隐藏正文".to_owned())
            }
            Some(log) => match log.opening() {
                Some(msg) => ("开场提问", msg),
                None => ("提示", "未在读取范围内找到可核对的开场提问".to_owned()),
            },
        };
        vec![PreviewMessage {
            role: role.into(),
            text,
        }]
    }
    fn copyable_id(&self, s: &Session) -> Option<String> {
        self.reopen(s).map(|l| l.header.id)
    }
    fn delete_session(&self, _: &Session, _: bool) -> ActionResult {
        ActionResult::err(READ_ONLY)
    }
    fn toggle_archive(&self, _: &Session) -> ActionResult {
        ActionResult::err(READ_ONLY)
    }
    fn resume_command(&self, _: &Session) -> Result<Vec<String>, String> {
        Err(LOCATE.into())
    }
    fn purge_project(&self, _: &Path, _: &str, _: bool) -> ActionResult {
        ActionResult::err(READ_ONLY)
    }
    fn list_data_entries(&self, directory: &Path) -> io::Result<Vec<DataEntry>> {
        let actual = self.checked_dir(directory)?;
        let mut result = vec![];
        let mut seen = HashSet::new();
        for item in fs::read_dir(actual)? {
            let item = item?;
            let meta = fs::symlink_metadata(item.path())?;
            if meta.is_symlink() || !(meta.is_dir() || meta.is_file()) {
                continue;
            }
            let (size_bytes, complete) = data_size(&item.path(), &mut seen);
            let description = if meta.is_dir() {
                if directory == self.root_dir() {
                    "DSH 项目会话目录"
                } else {
                    "DSH 会话目录，可能包含多代日志"
                }
            } else if item.file_name() == "session.lock" {
                "写入协调文件，存在不代表会话正在运行"
            } else {
                "DSH 本地文件"
            };
            result.push(DataEntry {
                source: self.kind(),
                path: directory.join(item.file_name()),
                kind: if meta.is_dir() { "目录" } else { "文件" },
                size_bytes,
                complete,
                updated: meta
                    .modified()
                    .ok()
                    .map(DateTime::from)
                    .unwrap_or(DateTime::UNIX_EPOCH),
                description: description.into(),
                impact: READ_ONLY.into(),
                basis: "DSH 本地布局".into(),
                action: "只读".into(),
                purge_target: None,
            });
        }
        Ok(result)
    }
    fn data_advice(&self, entries: &[DataEntry]) -> Vec<String> {
        vec![
            format!(
                "sessions/ 占用约 {}，含历史日志。",
                human_size(Some(entries.iter().map(|e| e.size_bytes).sum()))
            ),
            "DSH 只读。请返回会话视图，按 c 复制 ID 到 DSH 侧栏搜索。".into(),
        ]
    }
}
