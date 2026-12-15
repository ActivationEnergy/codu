use crate::models::Session;
use chrono::{DateTime, NaiveDateTime, Utc};
use std::collections::HashSet;
use std::fs::{self, File, Metadata};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const DEFAULT_OPERATION_TIMEOUT_SECS: f64 = 30.0;
const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";
const PREVIEW_MAX_LINE_BYTES: usize = 256 * 1024;
const PREVIEW_HEAD_BYTES: usize = 256 * 1024;
const PREVIEW_TAIL_CHUNK_BYTES: u64 = 512 * 1024;
const PREVIEW_SMALL_FILE_MAX_BYTES: u64 = 512 * 1024;

/// Return allocated disk bytes on Unix (`blocks * 512`) or file length elsewhere.
pub fn allocated_bytes(meta: &Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.blocks().saturating_mul(512)
    }
    #[cfg(not(unix))]
    {
        meta.len()
    }
}

/// Measure allocated disk usage, counting hard links once and never following symlinks.
pub fn data_size(path: &Path, seen: &mut HashSet<(u64, u64)>) -> (u64, bool) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return (0, false);
    };

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if !seen.insert((meta.dev(), meta.ino())) {
            return (0, true);
        }
    }
    #[cfg(not(unix))]
    let _ = seen;

    let mut total = allocated_bytes(&meta);
    if !meta.is_dir() {
        return (total, true);
    }

    let Ok(entries) = fs::read_dir(path) else {
        return (total, false);
    };

    let mut complete = true;
    for entry_res in entries {
        match entry_res {
            Ok(entry) => {
                let (size, ok) = data_size(&entry.path(), seen);
                total = total.saturating_add(size);
                complete &= ok;
            }
            Err(_) => {
                complete = false;
            }
        }
    }
    (total, complete)
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
mod nofollow_flags {
    pub const O_NOFOLLOW: i32 = 0x0100;
    pub const O_NONBLOCK: i32 = 0x0004;
}

#[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
mod nofollow_flags {
    pub const O_NOFOLLOW: i32 = 0o0100000;
    pub const O_NONBLOCK: i32 = 0o0004000;
}

#[cfg(all(
    target_os = "linux",
    not(any(
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "mips",
        target_arch = "powerpc",
        target_arch = "sparc"
    ))
))]
mod nofollow_flags {
    pub const O_NOFOLLOW: i32 = 0o0400000;
    pub const O_NONBLOCK: i32 = 0o0004000;
}

/// Open a regular non-symlink file without following symlinks or blocking on special files.
pub fn open_regular_nofollow(path: &Path) -> io::Result<File> {
    let lmeta = fs::symlink_metadata(path)?;
    if lmeta.file_type().is_symlink() || !lmeta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "target must be a regular non-symlink file",
        ));
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
        all(
            target_os = "linux",
            not(any(target_arch = "mips", target_arch = "powerpc", target_arch = "sparc"))
        )
    ))]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(nofollow_flags::O_NOFOLLOW | nofollow_flags::O_NONBLOCK)
            .open(path)?
    };
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
        all(
            target_os = "linux",
            not(any(target_arch = "mips", target_arch = "powerpc", target_arch = "sparc"))
        )
    )))]
    let file = File::open(path)?;

    let fmeta = file.metadata()?;
    if !fmeta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "opened target is not a regular file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (fmeta.dev(), fmeta.ino()) != (lmeta.dev(), lmeta.ino()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "target file changed during open",
            ));
        }
    }
    Ok(file)
}

/// Verify that `path` itself is an existing non-symlink directory and return its canonical path.
pub fn ensure_real_dir(path: &Path) -> io::Result<PathBuf> {
    if path
        .components()
        .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "target path must not contain '.' or '..' components",
        ));
    }
    let check_path: PathBuf = path.components().collect();
    if check_path.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "target path must not be empty",
        ));
    }
    let lmeta = fs::symlink_metadata(&check_path)?;
    if lmeta.file_type().is_symlink() || !lmeta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "target must be a non-symlink directory",
        ));
    }
    let canon = fs::canonicalize(&check_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let cmeta = fs::symlink_metadata(&canon)?;
        if !cmeta.is_dir() || (cmeta.dev(), cmeta.ino()) != (lmeta.dev(), lmeta.ino()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "directory changed during verification",
            ));
        }
    }
    Ok(canon)
}

/// Return true when `path` is absolute or rooted at `~` (`~`, `~/...`, `~\...`).
pub fn is_absolute_or_tilde(path: &str) -> bool {
    Path::new(path).is_absolute()
        || path == "~"
        || path.starts_with("~/")
        || path.starts_with("~\\")
}

/// Read freelist bytes from the first 100 bytes of a SQLite database without following symlinks or touching WAL/SHM.
pub fn sqlite_free_bytes(path: &Path) -> Option<u64> {
    let mut file = open_regular_nofollow(path).ok()?;
    let mut header = [0u8; 100];
    file.read_exact(&mut header).ok()?;

    if &header[0..16] != SQLITE_MAGIC {
        return None;
    }

    let raw_page_size = u16::from_be_bytes([header[16], header[17]]);
    if raw_page_size == 0 {
        return None;
    }
    let page_size: u64 = if raw_page_size == 1 {
        65_536
    } else {
        u64::from(raw_page_size)
    };
    let freelist_count = u32::from_be_bytes([header[36], header[37], header[38], header[39]]);
    page_size.checked_mul(u64::from(freelist_count))
}

pub(crate) fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()))
        .map(PathBuf::from)
}

pub(crate) fn expand_tilde(path: &Path) -> PathBuf {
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

pub(crate) fn is_executable(path: &Path) -> bool {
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

pub(crate) fn find_in_path(binary: &str) -> Option<PathBuf> {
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

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    out
}

/// Expand `~` and normalize a directory path without requiring it to exist.
pub fn canonical_directory(path: &Path) -> PathBuf {
    let expanded = expand_tilde(path);
    if let Ok(canon) = fs::canonicalize(&expanded) {
        return canon;
    }

    let abs = if expanded.is_absolute() {
        expanded
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(expanded)
    } else {
        expanded
    };

    let normalized = lexical_normalize(&abs);
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = normalized.as_path();

    loop {
        if let Ok(canon) = fs::canonicalize(cursor) {
            let mut result = canon;
            for part in tail.iter().rev() {
                result.push(part);
            }
            return result;
        }
        match (cursor.file_name(), cursor.parent()) {
            (Some(name), Some(parent)) => {
                tail.push(name.to_os_string());
                cursor = parent;
            }
            _ => return normalized,
        }
    }
}

/// Replace the current user's home prefix with `~` for display.
pub fn shorten_home(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    let Some(home) = home_dir() else {
        return path.to_string();
    };
    let home_str = home.to_string_lossy();
    if path == home_str.as_ref() {
        return "~".to_string();
    }
    let prefix = format!("{home_str}{}", std::path::MAIN_SEPARATOR);
    if let Some(rest) = path.strip_prefix(&prefix) {
        return format!("~{}{rest}", std::path::MAIN_SEPARATOR);
    }
    path.to_string()
}

/// Format a byte count using compact binary units, or `?` when unknown.
pub fn human_size(size: Option<u64>) -> String {
    let Some(bytes) = size else {
        return "?".to_string();
    };
    let mut value = bytes as f64;
    for unit in ["B", "K", "M", "G", "T"] {
        if value < 1024.0 || unit == "T" {
            return if unit == "B" {
                format!("{}{unit}", value as u64)
            } else {
                format!("{value:.1}{unit}")
            };
        }
        value /= 1024.0;
    }
    unreachable!()
}

fn accumulate_session_sizes(sessions: &[Session]) -> (u64, usize) {
    let mut total: u64 = 0;
    let mut unknown: usize = 0;
    for session in sessions {
        match session.size_bytes {
            Some(bytes) => total = total.saturating_add(bytes),
            None => unknown += 1,
        }
    }
    (total, unknown)
}

/// Summarize known bytes across sessions without treating unavailable sizes as zero.
pub fn session_size_summary(sessions: &[Session]) -> String {
    let (total, unknown) = accumulate_session_sizes(sessions);
    if unknown > 0 {
        format!(
            "已知大小 {}，{unknown} 个会话大小未知",
            human_size(Some(total))
        )
    } else {
        human_size(Some(total))
    }
}

/// Format a compact session size summary for the TUI context bar (e.g. `12.0M (+2?)`).
pub fn compact_session_size_summary(sessions: &[Session]) -> String {
    let (total, unknown) = accumulate_session_sizes(sessions);
    if unknown > 0 {
        format!("{} (+{unknown}?)", human_size(Some(total)))
    } else {
        human_size(Some(total))
    }
}

/// Strip ANSI escapes, replace control characters with spaces, and trim outer whitespace
/// (preserving internal spacing in paths such as `/My Folder/proj`).
pub fn sanitize_single_line(value: &str) -> String {
    let stripped = strip_ansi_escapes(value);
    let cleaned: String = stripped
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    cleaned.trim().to_string()
}

/// Strip ANSI escapes, normalize control characters, and collapse whitespace so text fits on one output row.
pub fn normalize_text(value: &str) -> String {
    let stripped = strip_ansi_escapes(value);
    let cleaned: String = stripped
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Parse an ISO-8601 timestamp into UTC.
pub fn parse_timestamp(value: &str) -> Option<DateTime<Utc>> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.with_timezone(&Utc));
    }
    for fmt in [
        "%Y-%m-%d %H:%M:%S%.f%:z",
        "%Y-%m-%dT%H:%M:%S%.f%z",
        "%Y-%m-%d %H:%M:%S%.f%z",
        "%Y-%m-%dT%H:%M:%S%:z",
        "%Y-%m-%d %H:%M:%S%:z",
    ] {
        if let Ok(dt) = DateTime::parse_from_str(trimmed, fmt) {
            return Some(dt.with_timezone(&Utc));
        }
    }
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, fmt) {
            return Some(naive.and_utc());
        }
    }
    None
}

/// Return the configured timeout for non-interactive provider operations (`CODU_TIMEOUT`).
pub fn operation_timeout() -> Duration {
    let Ok(raw) = std::env::var("CODU_TIMEOUT") else {
        return Duration::from_secs_f64(DEFAULT_OPERATION_TIMEOUT_SECS);
    };
    match raw.trim().parse::<f64>() {
        Ok(val) if val.is_finite() && val > 0.0 => Duration::from_secs_f64(val),
        _ => Duration::from_secs_f64(DEFAULT_OPERATION_TIMEOUT_SECS),
    }
}

/// Return terminal display cell width using Unicode East Asian Width rules.
pub fn display_width(value: &str) -> usize {
    UnicodeWidthStr::width(value)
}

/// Fit text into `width` terminal cells, appending `…` when truncated.
pub fn fit_text(value: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let total_width = display_width(value);
    if total_width <= width {
        return format!("{value}{}", " ".repeat(width - total_width));
    }
    if width == 1 {
        return "…".to_string();
    }

    let mut out = String::new();
    let mut used = 0usize;
    for ch in value.chars() {
        let cw = ch.width().unwrap_or(0);
        if used + cw > width - 1 {
            break;
        }
        out.push(ch);
        used += cw;
    }
    out.push('…');
    out.push_str(&" ".repeat(width.saturating_sub(used + 1)));
    out
}

/// Fit text (such as a path) by retaining its trailing suffix, prepending `…` when truncated.
pub fn fit_text_end(value: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let total_width = display_width(value);
    if total_width <= width {
        return format!("{value}{}", " ".repeat(width - total_width));
    }
    if width == 1 {
        return "…".to_string();
    }

    let mut clusters: Vec<String> = Vec::new();
    for ch in value.chars() {
        let cw = ch.width().unwrap_or(0);
        if cw == 0 && !clusters.is_empty() {
            if let Some(last) = clusters.last_mut() {
                last.push(ch);
            }
        } else {
            clusters.push(ch.to_string());
        }
    }

    let mut suffix: Vec<&str> = Vec::new();
    let mut used = 0usize;
    for cluster in clusters.iter().rev() {
        let cw = display_width(cluster);
        if used + cw > width - 1 {
            break;
        }
        suffix.push(cluster.as_str());
        used += cw;
    }

    let mut out = String::from("…");
    for part in suffix.into_iter().rev() {
        out.push_str(part);
    }
    out.push_str(&" ".repeat(width.saturating_sub(used + 1)));
    out
}

/// Validate that a session identifier cannot cause CLI option injection or path traversal.
pub fn is_safe_session_id(id: &str) -> bool {
    if id.is_empty() || id.starts_with('-') || id.starts_with('.') {
        return false;
    }
    if id
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == '\0' || c == '/' || c == '\\')
    {
        return false;
    }
    let mut comps = Path::new(id).components();
    matches!(
        (comps.next(), comps.next()),
        (Some(Component::Normal(_)), None)
    )
}

/// Strip ANSI CSI (`ESC [ ... final`) and OSC (`ESC ] ... (BEL | ESC \)`) escape sequences
/// while preserving surrounding UTF-8 text.
pub fn strip_ansi_escapes(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    let mut last_copied = 0usize;

    while i < bytes.len() {
        if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'[') {
            out.push_str(&input[last_copied..i]);
            let mut j = i + 2;
            while j < bytes.len() && (0x20..=0x3f).contains(&bytes[j]) {
                j += 1;
            }
            if j < bytes.len() && (0x40..=0x7e).contains(&bytes[j]) {
                j += 1;
            }
            i = j;
            last_copied = j;
        } else if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b']') {
            out.push_str(&input[last_copied..i]);
            let mut j = i + 2;
            while j < bytes.len() {
                if bytes[j] == 0x07 {
                    j += 1;
                    break;
                }
                if bytes[j] == 0x1b && bytes.get(j + 1) == Some(&b'\\') {
                    j += 2;
                    break;
                }
                if matches!(bytes[j], b'\n' | b'\r') {
                    break;
                }
                j += 1;
            }
            i = j;
            last_copied = j;
        } else {
            i += 1;
        }
    }
    out.push_str(&input[last_copied..]);
    out
}

/// Strip ANSI escape sequences (`ESC [ ...` CSI and `ESC ] ...` OSC) while preserving surrounding UTF-8 text.
pub fn strip_ansi_csi(input: &str) -> String {
    strip_ansi_escapes(input)
}

/// Stream lines from `path`, bounding per-line buffering at `max_line_bytes`.
///
/// Lines exceeding `max_line_bytes` (excluding `\n`) are skipped in constant memory
/// without growing the internal buffer. Stops early if `f` returns `false`.
pub fn for_each_bounded_line<F>(path: &Path, max_line_bytes: usize, mut f: F) -> io::Result<()>
where
    F: FnMut(&[u8]) -> bool,
{
    let file = open_regular_nofollow(path)?;
    let mut reader = BufReader::new(file);
    let mut buf: Vec<u8> = Vec::new();
    let mut skipping = false;

    loop {
        let available = match reader.fill_buf() {
            Ok(chunk) => chunk,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if available.is_empty() {
            if !skipping && !buf.is_empty() {
                let _ = f(&buf);
            }
            break;
        }

        if let Some(newline_pos) = available.iter().position(|&b| b == b'\n') {
            let piece = &available[..newline_pos];
            if !skipping {
                if buf.len().saturating_add(piece.len()) <= max_line_bytes {
                    buf.extend_from_slice(piece);
                    let keep_going = f(&buf);
                    buf.clear();
                    reader.consume(newline_pos + 1);
                    if !keep_going {
                        break;
                    }
                    continue;
                }
                buf.clear();
            }
            skipping = false;
            buf.clear();
            reader.consume(newline_pos + 1);
        } else {
            let len = available.len();
            if !skipping {
                if buf.len().saturating_add(len) <= max_line_bytes {
                    buf.extend_from_slice(available);
                } else {
                    // Discard accumulated bytes immediately so memory never exceeds max_line_bytes.
                    buf.clear();
                    skipping = true;
                }
            }
            reader.consume(len);
        }
    }

    Ok(())
}

/// Bounded head and tail byte lines with their exact absolute byte offsets in the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundedPreviewLines {
    pub head: Vec<(u64, Vec<u8>)>,
    pub tail: Vec<(u64, Vec<u8>)>,
}

fn collect_bounded_lines(
    buf: &[u8],
    base_offset: u64,
    drop_first_partial: bool,
    drop_last_partial: bool,
) -> Vec<(u64, Vec<u8>)> {
    let mut start = if drop_first_partial {
        let Some(first_nl) = buf.iter().position(|&b| b == b'\n') else {
            return Vec::new();
        };
        first_nl + 1
    } else {
        0
    };

    let mut lines = Vec::new();
    while start < buf.len() {
        if let Some(rel_nl) = buf[start..].iter().position(|&b| b == b'\n') {
            let end = start + rel_nl;
            let slice = &buf[start..end];
            if !slice.is_empty() && slice.len() <= PREVIEW_MAX_LINE_BYTES {
                lines.push((base_offset + start as u64, slice.to_vec()));
            }
            start = end + 1;
        } else {
            if !drop_last_partial {
                let slice = &buf[start..];
                if !slice.is_empty() && slice.len() <= PREVIEW_MAX_LINE_BYTES {
                    lines.push((base_offset + start as u64, slice.to_vec()));
                }
            }
            break;
        }
    }
    lines
}

/// Read bounded head/tail lines from a regular file for conversation preview.
///
/// Rejects symlinks and non-regular files. Reads at most `512 KiB` in one pass when
/// `len <= 512 KiB`; otherwise reads a `256 KiB` head window and a `512 KiB` tail window
/// (stepping back by at most one more `512 KiB` chunk if the first tail window yielded zero
/// valid lines, capped at `1.25 MiB` total).
pub fn read_bounded_preview_lines(path: &Path) -> io::Result<BoundedPreviewLines> {
    let mut file = open_regular_nofollow(path)?;
    let file_len = file.metadata()?.len();

    if file_len <= PREVIEW_SMALL_FILE_MAX_BYTES {
        let mut buf = Vec::with_capacity(file_len as usize);
        (&mut file)
            .take(PREVIEW_SMALL_FILE_MAX_BYTES)
            .read_to_end(&mut buf)?;
        let head = collect_bounded_lines(&buf, 0, false, false);
        return Ok(BoundedPreviewLines {
            head,
            tail: Vec::new(),
        });
    }

    let mut head_buf = Vec::with_capacity(PREVIEW_HEAD_BYTES);
    (&mut file)
        .take(PREVIEW_HEAD_BYTES as u64)
        .read_to_end(&mut head_buf)?;
    let head = collect_bounded_lines(&head_buf, 0, false, true);

    let tail1_start = file_len.saturating_sub(PREVIEW_TAIL_CHUNK_BYTES);
    file.seek(SeekFrom::Start(tail1_start))?;
    let mut tail1_buf = Vec::with_capacity(PREVIEW_TAIL_CHUNK_BYTES as usize);
    (&mut file)
        .take(PREVIEW_TAIL_CHUNK_BYTES)
        .read_to_end(&mut tail1_buf)?;
    let mut tail = collect_bounded_lines(&tail1_buf, tail1_start, tail1_start > 0, false);

    if tail.is_empty() && tail1_start > 0 {
        let tail2_start = tail1_start.saturating_sub(PREVIEW_TAIL_CHUNK_BYTES);
        let tail2_len = tail1_start - tail2_start;
        file.seek(SeekFrom::Start(tail2_start))?;
        let mut combined = Vec::with_capacity(tail2_len as usize + tail1_buf.len());
        (&mut file).take(tail2_len).read_to_end(&mut combined)?;
        combined.extend_from_slice(&tail1_buf);
        tail = collect_bounded_lines(&combined, tail2_start, tail2_start > 0, false);
    }

    Ok(BoundedPreviewLines { head, tail })
}

/// Responsive column widths for the upgraded session table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionTableLayout {
    pub updated_width: usize,
    pub title_width: usize,
    pub cwd_width: usize,
}

/// Compute responsive `(updated_width, title_width, cwd_width)` for `terminal_width`.
pub fn session_table_layout(terminal_width: usize) -> SessionTableLayout {
    // Fixed prefix before UPDATED:
    // marker(2) + src(6) + space(1) + status(8) + space(1) + del(6) + space(1) + size(7) + space(1) = 33
    let updated_width = if terminal_width >= 96 {
        16
    } else if terminal_width >= 64 {
        11
    } else {
        0
    };

    let fixed_width = 33
        + if updated_width > 0 {
            updated_width + 2
        } else {
            0
        };
    let usable = terminal_width.saturating_sub(1 + fixed_width);

    if terminal_width >= 76 {
        let min_cwd = if terminal_width >= 96 { 12 } else { 10 };
        if usable >= 14 + 2 + min_cwd {
            let desired_title = (terminal_width / 4).clamp(14, 28);
            let max_title = usable - 2 - min_cwd;
            let title_width = desired_title.min(max_title);
            let cwd_width = usable - 2 - title_width;
            return SessionTableLayout {
                updated_width,
                title_width,
                cwd_width,
            };
        }
    }

    SessionTableLayout {
        updated_width,
        title_width: usable,
        cwd_width: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::ProviderKind;
    use chrono::TimeZone;
    use std::io::Write;
    use tempfile::TempDir;

    #[test]
    fn test_data_size_dedups_hardlinks_and_ignores_symlinks() {
        let dir = TempDir::new().unwrap();
        let outside = TempDir::new().unwrap();

        let file_a = dir.path().join("a.bin");
        let file_b = dir.path().join("b.bin");
        let outside_file = outside.path().join("big.bin");

        let payload = vec![0xABu8; 16 * 1024];
        fs::write(&file_a, &payload).unwrap();
        fs::hard_link(&file_a, &file_b).unwrap();
        fs::write(&outside_file, vec![0xCDu8; 128 * 1024]).unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.path(), dir.path().join("link_dir")).unwrap();
            std::os::unix::fs::symlink(&outside_file, dir.path().join("link_file")).unwrap();
        }

        let (single_size, single_ok) = data_size(&file_a, &mut HashSet::new());
        assert!(single_ok);
        assert!(single_size > 0);

        let (total, complete) = data_size(dir.path(), &mut HashSet::new());
        assert!(complete);
        assert!(
            total < single_size * 2,
            "hardlink should be counted once: total={total}, single={single_size}"
        );
        assert!(
            total < 64 * 1024,
            "symlink target should not be traversed: total={total}"
        );
    }

    #[test]
    fn test_sqlite_free_bytes_reads_header_and_skips_symlinks() {
        let dir = TempDir::new().unwrap();

        let make_header = |magic: &[u8; 16], page_size: u16, freelist_count: u32| -> [u8; 100] {
            let mut buf = [0u8; 100];
            buf[0..16].copy_from_slice(magic);
            buf[16..18].copy_from_slice(&page_size.to_be_bytes());
            buf[36..40].copy_from_slice(&freelist_count.to_be_bytes());
            buf
        };

        let db1 = dir.path().join("valid1.sqlite");
        fs::write(&db1, make_header(b"SQLite format 3\0", 4096, 5)).unwrap();
        assert_eq!(sqlite_free_bytes(&db1), Some(20480));

        let db2 = dir.path().join("valid2.sqlite");
        fs::write(&db2, make_header(b"SQLite format 3\0", 1, 2)).unwrap();
        assert_eq!(sqlite_free_bytes(&db2), Some(131072));

        let zero_page = dir.path().join("zero_page.sqlite");
        fs::write(&zero_page, make_header(b"SQLite format 3\0", 0, 2)).unwrap();
        assert_eq!(sqlite_free_bytes(&zero_page), None);

        let bad_magic = dir.path().join("bad_magic.sqlite");
        fs::write(&bad_magic, make_header(b"Not SQLite!!!!!\0", 4096, 5)).unwrap();
        assert_eq!(sqlite_free_bytes(&bad_magic), None);

        let short_file = dir.path().join("short.sqlite");
        let mut f = fs::File::create(&short_file).unwrap();
        f.write_all(b"SQLite format 3\0").unwrap();
        assert_eq!(sqlite_free_bytes(&short_file), None);

        #[cfg(unix)]
        {
            let link = dir.path().join("link.sqlite");
            std::os::unix::fs::symlink(&db1, &link).unwrap();
            assert_eq!(sqlite_free_bytes(&link), None);
        }
    }

    #[test]
    fn test_wide_char_fit_text_and_fit_text_end() {
        assert_eq!(display_width("中文abc"), 7);

        let fitted = fit_text("你好世界和平", 6);
        assert_eq!(display_width(&fitted), 6);
        assert_eq!(fitted, "你好… ");

        let fitted_end = fit_text_end("/Users/xiaojf/projects/我的超长项目", 16);
        assert_eq!(display_width(&fitted_end), 16);
        assert!(fitted_end.starts_with('…'));
        assert!(fitted_end.contains("我的超长项目"));

        assert_eq!(fit_text("abc", 0), "");
        assert_eq!(fit_text("abc", 1), "…");
        assert_eq!(fit_text_end("abc", 0), "");
        assert_eq!(fit_text_end("abc", 1), "…");
    }

    #[test]
    fn test_misc_formatting_and_time_helpers() {
        assert_eq!(human_size(None), "?");
        assert_eq!(human_size(Some(0)), "0B");
        assert_eq!(human_size(Some(1024)), "1.0K");
        assert_eq!(normalize_text("  hello\n\tworld  "), "hello world");
        assert!(parse_timestamp("2026-12-05T16:44:30Z").is_some());
        assert!(parse_timestamp("2026-12-05T16:44:30+08:00").is_some());
        assert!(parse_timestamp("").is_none());
        assert!(parse_timestamp("not-a-date").is_none());

        let dir = TempDir::new().unwrap();
        let non_existent = dir.path().join("a").join("..").join("b");
        let resolved = canonical_directory(&non_existent);
        assert!(resolved.ends_with("b"));
        assert!(!resolved.to_string_lossy().contains(".."));

        let sessions = vec![
            Session {
                dsh: None,
                source: ProviderKind::Codex,
                updated: Utc.timestamp_opt(100, 0).single().unwrap(),
                state: "active".to_string(),
                status: "unknown".to_string(),
                runtime_state: crate::models::SessionRuntimeState::Unknown,
                can_resume: true,
                has_official_delete: false,
                has_local_delete: false,
                is_current_dir: false,
                session_id: "1".to_string(),
                size_bytes: Some(2048),
                size_error: None,
                title: "t".to_string(),
                cwd: String::new(),
                path: None,
            },
            Session {
                dsh: None,
                source: ProviderKind::Agy,
                updated: Utc.timestamp_opt(100, 0).single().unwrap(),
                state: "local".to_string(),
                status: "unknown".to_string(),
                runtime_state: crate::models::SessionRuntimeState::Unknown,
                can_resume: true,
                has_official_delete: false,
                has_local_delete: false,
                is_current_dir: false,
                session_id: "2".to_string(),
                size_bytes: None,
                size_error: None,
                title: "t2".to_string(),
                cwd: String::new(),
                path: None,
            },
        ];
        assert_eq!(
            session_size_summary(&sessions),
            "已知大小 2.0K，1 个会话大小未知"
        );
        assert_eq!(session_size_summary(&sessions[..1]), "2.0K");

        if let Some(home) = home_dir() {
            assert_eq!(shorten_home(&home.to_string_lossy()), "~");
            let sub = home.join("projects");
            assert_eq!(shorten_home(&sub.to_string_lossy()), "~/projects");
        }
    }

    #[test]
    fn test_is_safe_session_id() {
        for valid in [
            "550e8400-e29b-41d4-a716-446655440000",
            "agent-abc123",
            "conv_1",
        ] {
            assert!(is_safe_session_id(valid), "expected valid: {valid:?}");
        }
        for invalid in [
            "",
            "-x",
            "--older-than=0s",
            ".hidden",
            "..",
            ".",
            "a/b",
            "a\\b",
            "a b",
            "a\0b",
            "a\nb",
        ] {
            assert!(
                !is_safe_session_id(invalid),
                "expected invalid: {invalid:?}"
            );
        }
    }

    #[test]
    fn test_strip_ansi_csi() {
        assert_eq!(strip_ansi_csi("\x1b[32mrunning\x1b[0m"), "running");
        assert_eq!(
            strip_ansi_csi("\x1b[1;38;5;208m中文\x1b[0m\x1b[2K完成"),
            "中文完成"
        );
        assert_eq!(strip_ansi_csi("plain text"), "plain text");
    }

    #[test]
    fn test_for_each_bounded_line_skips_oversized_lines() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("bounded.jsonl");

        let mut content = Vec::new();
        content.extend_from_slice(b"{\"id\":1}\n");
        content.extend_from_slice(&vec![b'x'; 700 * 1024]);
        content.push(b'\n');
        content.extend_from_slice(b"{\"id\":2}\n");
        fs::write(&path, &content).unwrap();

        let mut seen = Vec::new();
        for_each_bounded_line(&path, 64 * 1024, |line| {
            seen.push(String::from_utf8_lossy(line).into_owned());
            true
        })
        .unwrap();

        assert_eq!(seen, vec!["{\"id\":1}", "{\"id\":2}"]);

        // Early stop when callback returns false
        let mut early = Vec::new();
        for_each_bounded_line(&path, 64 * 1024, |line| {
            early.push(String::from_utf8_lossy(line).into_owned());
            false
        })
        .unwrap();
        assert_eq!(early, vec!["{\"id\":1}"]);
    }

    #[test]
    fn test_read_bounded_preview_lines_small_and_large_utf8() {
        let dir = TempDir::new().unwrap();

        // 1. Small file (<= 512 KiB): single pass in `head`, empty `tail`
        let small_path = dir.path().join("small.jsonl");
        let small_data = b"first line\nsecond line\n";
        fs::write(&small_path, small_data).unwrap();
        let small_res = read_bounded_preview_lines(&small_path).unwrap();
        assert!(small_res.tail.is_empty());
        assert_eq!(
            small_res.head,
            vec![
                (0u64, b"first line".to_vec()),
                (11u64, b"second line".to_vec()),
            ]
        );

        // 2. Large file (> 1.3 MiB) with multibyte Chinese text crossing file_len - 512 KiB
        //    and a > 300 KiB oversized line inside the tail window.
        let large_path = dir.path().join("large.jsonl");
        let mut large = Vec::new();
        let head_line = "head-用户消息\n".as_bytes();
        large.extend_from_slice(head_line);
        // Fill ~950 KiB with Chinese UTF-8 lines so file_len - 512 KiB lands in Chinese text
        let filler_line = "边界中文字符测试填充内容\n".as_bytes();
        while large.len() < 950 * 1024 {
            large.extend_from_slice(filler_line);
        }
        // Append an oversized 320 KiB line inside the tail region
        let oversized_offset = large.len() as u64;
        large.extend_from_slice(&vec![b'a'; 320 * 1024]);
        large.push(b'\n');
        // Append final valid UTF-8 lines in the tail
        let tail1_offset = large.len() as u64;
        let tail1 = "tail-用户消息一\n".as_bytes();
        large.extend_from_slice(tail1);
        let tail2_offset = large.len() as u64;
        let tail2 = "tail-助手回复二\n".as_bytes();
        large.extend_from_slice(tail2);
        while large.len() < 1400 * 1024 {
            large.extend_from_slice("尾随行中文测试\n".as_bytes());
        }
        let final_line = "tail-最终消息\n".as_bytes();
        // Adjust length so final (file_len - 512 KiB) lands strictly mid-UTF-8 char
        while (large[large.len() + final_line.len() - 512 * 1024] & 0xC0) != 0x80 {
            large.extend_from_slice(b"x\n");
        }
        let final_offset = large.len() as u64;
        large.extend_from_slice(final_line);
        let boundary = large.len() - 512 * 1024;
        assert!(large.len() > 1300 * 1024);
        assert_eq!(
            large[boundary] & 0xC0,
            0x80,
            "file_len - 512 KiB should land mid-UTF-8 character"
        );

        // Ensure boundary file_len - 512 KiB does not panic and handles partial multibyte boundary
        fs::write(&large_path, &large).unwrap();
        let large_res = read_bounded_preview_lines(&large_path).unwrap();
        assert_eq!(
            large_res.head[0],
            (
                0,
                b"head-\xe7\x94\xa8\xe6\x88\xb7\xe6\xb6\x88\xe6\x81\xaf".to_vec()
            )
        );
        assert!(
            !large_res
                .tail
                .iter()
                .any(|(off, _)| *off == oversized_offset),
            "oversized > 256 KiB line must be skipped"
        );
        assert!(large_res.tail.contains(&(
            tail1_offset,
            b"tail-\xe7\x94\xa8\xe6\x88\xb7\xe6\xb6\x88\xe6\x81\xaf\xe4\xb8\x80".to_vec()
        )));
        assert!(large_res.tail.contains(&(
            tail2_offset,
            b"tail-\xe5\x8a\xa9\xe6\x89\x8b\xe5\x9b\x9e\xe5\xa4\x8d\xe4\xba\x8c".to_vec()
        )));
        assert!(large_res.tail.contains(&(
            final_offset,
            b"tail-\xe6\x9c\x80\xe7\xbb\x88\xe6\xb6\x88\xe6\x81\xaf".to_vec()
        )));
        for (_, bytes) in large_res.head.iter().chain(large_res.tail.iter()) {
            assert!(std::str::from_utf8(bytes).is_ok());
            assert!(bytes.len() <= 256 * 1024);
        }

        // 3. Large file ending in a 600 KiB single line falls back to a second 512 KiB chunk
        let fallback_path = dir.path().join("tail_giant.jsonl");
        let mut fb = Vec::new();
        fb.extend_from_slice(b"head-msg\n");
        while fb.len() < 800 * 1024 {
            fb.extend_from_slice(b"middle-normal-line\n");
        }
        let last_valid_off = fb.len() as u64;
        let last_valid = b"last-valid-before-giant";
        fb.extend_from_slice(last_valid);
        fb.push(b'\n');
        let giant_off = fb.len() as u64;
        fb.extend_from_slice(&vec![b'z'; 600 * 1024]);
        fb.push(b'\n');
        fs::write(&fallback_path, &fb).unwrap();

        let fb_res = read_bounded_preview_lines(&fallback_path).unwrap();
        assert!(
            !fb_res.tail.is_empty(),
            "second 512 KiB chunk should recover lines"
        );
        assert!(fb_res.tail.contains(&(last_valid_off, last_valid.to_vec())));
        assert!(!fb_res.tail.iter().any(|(off, _)| *off == giant_off));

        // 4. Rejects symlinks and directories
        #[cfg(unix)]
        {
            let link = dir.path().join("link.jsonl");
            std::os::unix::fs::symlink(&small_path, &link).unwrap();
            assert!(read_bounded_preview_lines(&link).is_err());
        }
        assert!(read_bounded_preview_lines(dir.path()).is_err());
    }

    #[test]
    fn test_session_table_layout_responsive() {
        let wide = session_table_layout(100);
        assert_eq!(wide.updated_width, 16);
        assert!(wide.cwd_width >= 12);

        let std80 = session_table_layout(80);
        assert_eq!(std80.updated_width, 11);
        assert!(std80.title_width >= 14);
        assert!(std80.cwd_width >= 10);

        let medium70 = session_table_layout(70);
        assert_eq!(medium70.updated_width, 11);
        assert_eq!(medium70.cwd_width, 0);
        assert!(medium70.title_width >= 14);

        let narrow58 = session_table_layout(58);
        assert_eq!(narrow58.updated_width, 0);
        assert_eq!(narrow58.cwd_width, 0);
        assert!(narrow58.title_width >= 12);
    }

    #[test]
    fn test_compact_session_size_summary() {
        let sessions = vec![
            Session {
                dsh: None,
                source: ProviderKind::Codex,
                updated: Utc.timestamp_opt(100, 0).single().unwrap(),
                state: "active".to_string(),
                status: "idle".to_string(),
                runtime_state: crate::models::SessionRuntimeState::Idle,
                can_resume: true,
                has_official_delete: true,
                has_local_delete: false,
                is_current_dir: false,
                session_id: "1".to_string(),
                size_bytes: Some(2048),
                size_error: None,
                title: "t".to_string(),
                cwd: String::new(),
                path: None,
            },
            Session {
                dsh: None,
                source: ProviderKind::Agy,
                updated: Utc.timestamp_opt(100, 0).single().unwrap(),
                state: "local".to_string(),
                status: "unknown".to_string(),
                runtime_state: crate::models::SessionRuntimeState::Unknown,
                can_resume: true,
                has_official_delete: false,
                has_local_delete: false,
                is_current_dir: false,
                session_id: "2".to_string(),
                size_bytes: None,
                size_error: None,
                title: "t2".to_string(),
                cwd: String::new(),
                path: None,
            },
        ];
        assert_eq!(compact_session_size_summary(&sessions), "2.0K (+1?)");
        assert_eq!(compact_session_size_summary(&sessions[..1]), "2.0K");
    }

    #[test]
    fn test_strip_ansi_escapes_osc_and_sanitize_single_line() {
        assert_eq!(strip_ansi_escapes("\x1b]0;Evil Title\x07safe"), "safe");
        assert_eq!(
            strip_ansi_escapes("\x1b]8;;https://evil.example\x1b\\click\x1b]8;;\x1b\\"),
            "click"
        );
        assert_eq!(
            strip_ansi_escapes("line1\x1b]0;unterminated\nline2"),
            "line1\nline2"
        );
        assert_eq!(
            strip_ansi_escapes("\x1b[31mred\x1b[0m\x1b]0;t\x07中文"),
            "red中文"
        );

        assert_eq!(
            normalize_text(" \x1b[31mhi\x1b[0m\x1b]0;osc\x07\tthere\r\n\u{0085}ok "),
            "hi there ok"
        );
        assert_eq!(
            sanitize_single_line("  /Users/me/My Folder/proj\x1b[31m\t\n "),
            "/Users/me/My Folder/proj"
        );
        assert_eq!(
            sanitize_single_line("/tmp/a\tb\nc\x1b]0;evil\x07d"),
            "/tmp/a b cd"
        );
    }

    #[test]
    fn test_open_regular_nofollow_ensure_real_dir_and_is_absolute_or_tilde() {
        assert!(is_absolute_or_tilde("/tmp/proj"));
        assert!(is_absolute_or_tilde("~"));
        assert!(is_absolute_or_tilde("~/proj"));
        assert!(is_absolute_or_tilde("~\\proj"));
        assert!(!is_absolute_or_tilde(""));
        assert!(!is_absolute_or_tilde("."));
        assert!(!is_absolute_or_tilde(".."));
        assert!(!is_absolute_or_tilde("rel/proj"));
        assert!(!is_absolute_or_tilde("~other/proj"));

        let dir = TempDir::new().unwrap();
        let real_sub = dir.path().join("real_sub");
        fs::create_dir_all(&real_sub).unwrap();
        let reg_file = real_sub.join("data.jsonl");
        fs::write(&reg_file, b"{\"ok\":true}\n").unwrap();

        assert!(open_regular_nofollow(&reg_file).is_ok());
        assert!(open_regular_nofollow(&real_sub).is_err());

        let canon_sub = ensure_real_dir(&real_sub).unwrap();
        assert_eq!(canon_sub, fs::canonicalize(&real_sub).unwrap());
        assert!(ensure_real_dir(&reg_file).is_err());

        #[cfg(unix)]
        {
            let link_file = dir.path().join("link.jsonl");
            std::os::unix::fs::symlink(&reg_file, &link_file).unwrap();
            assert!(open_regular_nofollow(&link_file).is_err());
            let mut seen = Vec::new();
            assert!(
                for_each_bounded_line(&link_file, 1024, |line| {
                    seen.push(line.to_vec());
                    true
                })
                .is_err()
            );
            assert!(seen.is_empty());

            let link_dir = dir.path().join("link_sub");
            std::os::unix::fs::symlink(&real_sub, &link_dir).unwrap();
            assert!(ensure_real_dir(&link_dir).is_err());
            let link_dir_slash = PathBuf::from(format!("{}/", link_dir.display()));
            assert!(ensure_real_dir(&link_dir_slash).is_err());
            let link_dir_dot = link_dir.join(".");
            assert!(
                ensure_real_dir(&link_dir_dot).is_err(),
                "ensure_real_dir must reject symlink_dir/."
            );
            let link_dir_dot_slash = PathBuf::from(format!("{}/./", link_dir.display()));
            assert!(
                ensure_real_dir(&link_dir_dot_slash).is_err(),
                "ensure_real_dir must reject symlink_dir/./"
            );
            assert!(ensure_real_dir(Path::new(".")).is_err());
            assert!(ensure_real_dir(&dir.path().join("..")).is_err());
            assert!(
                ensure_real_dir(&dir.path().join("real_sub").join("..").join("real_sub")).is_err()
            );

            // Non-UTF-8 directory path with trailing slash works cleanly (no lossy conversion),
            // while non-UTF-8 symlink/. is still rejected.
            {
                use std::ffi::OsStr;
                use std::os::unix::ffi::OsStrExt;
                let raw_name = OsStr::from_bytes(b"dir-\xff-utf8");
                let non_utf8_dir = dir.path().join(raw_name);
                if fs::create_dir_all(&non_utf8_dir).is_ok() {
                    let mut with_slash = non_utf8_dir.as_os_str().to_os_string();
                    with_slash.push("/");
                    assert!(ensure_real_dir(Path::new(&with_slash)).is_ok());

                    let non_utf8_link = dir.path().join(OsStr::from_bytes(b"link-\xff-utf8"));
                    std::os::unix::fs::symlink(&non_utf8_dir, &non_utf8_link).unwrap();
                    assert!(ensure_real_dir(&non_utf8_link.join(".")).is_err());
                }
            }

            let fifo_path = dir.path().join("pipe.jsonl");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo_path)
                .status()
                .expect("mkfifo should run on unix");
            assert!(status.success());
            assert!(open_regular_nofollow(&fifo_path).is_err());
            assert!(for_each_bounded_line(&fifo_path, 1024, |_| true).is_err());
            assert!(read_bounded_preview_lines(&fifo_path).is_err());
            assert!(sqlite_free_bytes(&fifo_path).is_none());
        }
    }
}
