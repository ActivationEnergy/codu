use crate::models::Session;
use chrono::{DateTime, NaiveDateTime, Utc};
use std::collections::HashSet;
use std::fs::{self, File, Metadata};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const DEFAULT_OPERATION_TIMEOUT_SECS: f64 = 30.0;
const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";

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

/// Read freelist bytes from the first 100 bytes of a SQLite database without following symlinks or touching WAL/SHM.
pub fn sqlite_free_bytes(path: &Path) -> Option<u64> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }

    let mut file = File::open(path).ok()?;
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

/// Summarize known bytes across sessions without treating unavailable sizes as zero.
pub fn session_size_summary(sessions: &[Session]) -> String {
    let mut total: u64 = 0;
    let mut unknown: usize = 0;
    for session in sessions {
        match session.size_bytes {
            Some(bytes) => total = total.saturating_add(bytes),
            None => unknown += 1,
        }
    }
    if unknown > 0 {
        format!("已知大小 {}，{unknown} 个会话大小未知", human_size(Some(total)))
    } else {
        human_size(Some(total))
    }
}

/// Collapse whitespace so a prompt fits on one output row.
pub fn normalize_text(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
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

/// Compute `(title_width, cwd_width)` for the multi-provider session table (`SRC` included).
pub fn session_column_widths(terminal_width: usize) -> (usize, usize) {
    // Columns before title: marker(2) + src(6) + space(1) + state(8) + space(1) + size(7) + space(1) + updated(16) + gap(2) = 44
    let fixed_width = 44usize;
    let usable = terminal_width.saturating_sub(1 + fixed_width);
    let title_width = (terminal_width / 4).clamp(18, 30);
    if terminal_width >= 72 && usable >= title_width + 2 + 12 {
        (title_width, usable - title_width - 2)
    } else {
        (usable, 0)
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
                source: ProviderKind::Codex,
                updated: Utc.timestamp_opt(100, 0).single().unwrap(),
                state: "active".to_string(),
                status: "unknown".to_string(),
                session_id: "1".to_string(),
                size_bytes: Some(2048),
                size_error: None,
                title: "t".to_string(),
                cwd: String::new(),
                path: None,
            },
            Session {
                source: ProviderKind::Agy,
                updated: Utc.timestamp_opt(100, 0).single().unwrap(),
                state: "local".to_string(),
                status: "unknown".to_string(),
                session_id: "2".to_string(),
                size_bytes: None,
                size_error: None,
                title: "t2".to_string(),
                cwd: String::new(),
                path: None,
            },
        ];
        assert_eq!(session_size_summary(&sessions), "已知大小 2.0K，1 个会话大小未知");
        assert_eq!(session_size_summary(&sessions[..1]), "2.0K");

        let (title_w, cwd_w) = session_column_widths(100);
        assert!(title_w >= 18);
        assert!(cwd_w >= 12);
        let (_, narrow_cwd_w) = session_column_widths(60);
        assert_eq!(narrow_cwd_w, 0);

        if let Some(home) = home_dir() {
            assert_eq!(shorten_home(&home.to_string_lossy()), "~");
            let sub = home.join("projects");
            assert_eq!(shorten_home(&sub.to_string_lossy()), "~/projects");
        }
    }
}
