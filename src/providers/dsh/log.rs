//! Read only the v4 header and, on demand, complete batches up to the opening prompt.
use crate::fs_util::{is_safe_session_id, normalize_text, open_regular_nofollow};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::Value;
use std::fs::{self, File, Metadata};
use std::io::{self, BufRead, BufReader, Read, Take};
use std::path::{Path, PathBuf};

const HEADER: u64 = 64 * 1024;
const INPUT: u64 = 1024 * 1024;
const OUTPUT: usize = 2 * 1024 * 1024;
const LINE: usize = 256 * 1024;
const EVENTS: usize = 128;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Header {
    #[serde(rename = "type")]
    kind: String,
    version: u64,
    pub id: String,
    pub created_at: i64,
    pub cwd: Option<String>,
    pub is_seeded: bool,
    delegation_depth: u64,
    origin: Option<String>,
    parent_session: Option<String>,
}

impl Header {
    pub fn inherited(&self) -> bool {
        self.is_seeded
            || self.delegation_depth != 0
            || self.origin.is_some()
            || self.parent_session.is_some()
    }
}

pub(super) struct Log {
    pub path: PathBuf,
    pub meta: Metadata,
    pub header: Header,
    pub created: DateTime<Utc>,
    pub history: usize,
    compressed: bool,
    reader: BufReader<Take<File>>,
    header_bytes: usize,
}

#[derive(Debug, PartialEq)]
pub(super) enum Failure {
    Format,
    Invalid,
    Io,
}

impl From<io::Error> for Failure {
    fn from(_: io::Error) -> Self {
        Self::Io
    }
}

fn generation(name: &str) -> Option<u64> {
    let stem = name
        .strip_suffix(".zstd")
        .unwrap_or(name)
        .strip_suffix(".jsonl")?;
    if stem == "session" {
        return Some(0);
    }
    let raw = stem.strip_prefix("session.v")?;
    if raw.is_empty() || raw.starts_with('0') || !raw.bytes().all(|n| n.is_ascii_digit()) {
        return None;
    }
    // A future generation, even one that overflows u64, must shadow older files.
    Some(raw.parse().unwrap_or(u64::MAX))
}

fn select(dir: &Path) -> Result<(PathBuf, usize), Failure> {
    let mut versions = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if let Some(n) = entry.file_name().to_str().and_then(generation) {
            versions.push((n, entry.path()));
        }
    }
    let Some((version, path)) = versions.iter().max_by_key(|(n, _)| *n) else {
        return Err(Failure::Invalid);
    };
    if *version != 4 {
        return Err(Failure::Format);
    }
    if versions.iter().filter(|(n, _)| n == version).count() != 1 {
        return Err(Failure::Invalid);
    }
    Ok((path.clone(), versions.len() - 1))
}

// DSH escapes non-ASCII and unsafe characters by UTF-16 code unit, not by UTF-8 byte.
fn encoded_id(id: &str) -> String {
    use std::fmt::Write;
    let mut result = String::new();
    for u in id.encode_utf16() {
        if u <= 127 && ((u as u8).is_ascii_alphanumeric() || b"._-".contains(&(u as u8))) {
            result.push(u as u8 as char)
        } else {
            write!(&mut result, "~{u:04X}").expect("writing into String");
        }
    }
    result
}

fn frame(input: &mut impl BufRead, limit: usize) -> io::Result<Vec<u8>> {
    let mut decoder = zstd::stream::read::Decoder::with_buffer(input)?.single_frame();
    decoder.window_log_max(23)?;
    let mut bytes = Vec::new();
    // Consume the frame trailer before trusting any output, including its checksum.
    decoder.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit || bytes.last() != Some(&b'\n') {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(bytes)
}

impl Log {
    pub fn open(dir: &Path) -> Result<Self, Failure> {
        let (path, history) = select(dir)?;
        let compressed = path.extension().is_some_and(|e| e == "zstd");
        let file = open_regular_nofollow(&path)?;
        let meta = file.metadata()?;
        let mut reader = BufReader::new(file.take(HEADER));
        let bytes = if compressed {
            frame(&mut reader, HEADER as usize).map_err(|_| Failure::Invalid)?
        } else {
            let mut line = Vec::new();
            reader.read_until(b'\n', &mut line)?;
            line
        };
        if bytes.last() != Some(&b'\n') || bytes[..bytes.len() - 1].contains(&b'\n') {
            return Err(Failure::Invalid);
        }
        let header: Header = serde_json::from_slice(&bytes).map_err(|_| Failure::Invalid)?;
        if header.kind != "session"
            || header.version != 4
            || !(0..=9_007_199_254_740_991).contains(&header.created_at)
            || !is_safe_session_id(&header.id)
            || dir
                .file_name()
                .is_none_or(|n| n != encoded_id(&header.id).as_str())
            || header
                .cwd
                .as_ref()
                .is_some_and(|s| !Path::new(s).is_absolute() || s.contains('\0'))
        {
            return Err(Failure::Invalid);
        }
        let created = DateTime::from_timestamp_millis(header.created_at).ok_or(Failure::Invalid)?;
        Ok(Self {
            path,
            meta,
            header,
            created,
            history,
            compressed,
            reader,
            header_bytes: bytes.len(),
        })
    }

    pub fn opening(mut self) -> Option<String> {
        if self.header.inherited() {
            return None;
        }
        let left = self.reader.get_ref().limit();
        self.reader.get_mut().set_limit(INPUT - HEADER + left);
        let mut remaining = OUTPUT - self.header_bytes;
        let mut seen = 0;
        // A frame can contain many events. Bound decoder starts as well as decompressed bytes.
        for _ in 0..EVENTS {
            if self.reader.fill_buf().ok()?.is_empty() {
                return None;
            }
            let bytes = if self.compressed {
                frame(&mut self.reader, remaining).ok()?
            } else {
                let mut line = Vec::new();
                (&mut self.reader)
                    .take(LINE as u64 + 1)
                    .read_until(b'\n', &mut line)
                    .ok()?;
                if line.last() != Some(&b'\n') {
                    return None;
                }
                line
            };
            remaining = remaining.checked_sub(bytes.len())?;
            for raw in bytes.split_inclusive(|b| *b == b'\n') {
                if seen >= EVENTS || raw.len() > LINE {
                    return None;
                }
                seen += 1;
                let event: Value = serde_json::from_slice(raw).ok()?;
                if event.get("type")?.as_str()? != "user/message"
                    || event["data"]["source"]["kind"] != "user"
                {
                    continue;
                }
                let text = event["data"]["content"]
                    .as_array()?
                    .iter()
                    .filter(|block| block["type"] == "text")
                    .filter_map(|block| block["text"].as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                let cleaned = normalize_text(&text);
                if !cleaned.is_empty() {
                    return Some(cleaned.chars().take(1600).collect());
                }
            }
        }
        None
    }
}
