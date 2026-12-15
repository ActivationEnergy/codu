use super::*;
use serde_json::json;
use std::io::Write;
use tempfile::TempDir;

fn header(id: &str, cwd: &Path) -> String {
    format!(
        "{}\n",
        json!({"type":"session","version":4,"id":id,"cwd":cwd,"createdAt":1734000000123i64,"isSeeded":false,"delegationDepth":0})
    )
}
fn frame(bytes: &[u8]) -> Vec<u8> {
    let mut enc = zstd::Encoder::new(Vec::new(), 1).unwrap();
    enc.include_checksum(true).unwrap();
    enc.write_all(bytes).unwrap();
    enc.finish().unwrap()
}
fn prompt(text: &str) -> String {
    format!(
        "{}\n",
        json!({"type":"user/message","data":{"source":{"kind":"user"},"content":[{"type":"image","text":"secret"},{"type":"text","text":text}]}})
    )
}
fn scan(p: &DshProvider) -> DiscoveryResult {
    p.discover_sessions(None, &|_| {})
}
fn sample() -> (TempDir, DshProvider, PathBuf) {
    let home = TempDir::new().unwrap();
    let p = DshProvider {
        home: home.path().into(),
    };
    let dir = p.root_dir().join("project/session-a");
    fs::create_dir_all(&dir).unwrap();
    (home, p, dir)
}
#[test]
fn identity_title_and_preview_are_checked_independently() {
    let (tmp, p, d) = sample();
    let id = "session-a";
    let cwd = tmp.path().join("导出 ");
    fs::create_dir(&cwd).unwrap();
    let path = d.join("session.v4.jsonl.zstd");
    let h = frame(header(id, &cwd).as_bytes());
    let ignore =
        frame(b"{\"type\":\"user/message\",\"data\":{\"source\":{\"kind\":\"system\"}}}\n");
    let message = frame(prompt("导出\u{1b}[32m Excel\n标题").as_bytes());
    fs::write(&path, [h.as_slice(), &ignore, &message].concat()).unwrap();
    fs::write(d.join("session.jsonl.zstd"), "old").unwrap();
    fs::write(d.join("session.lock"), "").unwrap();
    let cache = tmp
        .path()
        .join("storages/session_projcache/sessions/session-a.json");
    fs::create_dir_all(cache.parent().unwrap()).unwrap();
    let mut doc = json!({"version":7,"record":{"identity":{"formatVersion":4,"createdAt":1734000000123i64,"cwd":cwd,"isSeeded":false,"inheritedEventCount":0},"rows":{"title":{"ver":1,"val":"导出清单"}}}});
    fs::write(&cache, doc.to_string()).unwrap();
    let s = p.discover_sessions(Some(&cwd), &|_| {}).sessions.remove(0);
    assert_eq!(s.title, "导出清单");
    assert_eq!(s.dsh.as_ref().unwrap().history, 1);
    assert_eq!(p.copyable_id(&s).as_deref(), Some(id));
    assert_eq!(p.session_preview(&s, 1)[0].text, "导出 Excel 标题");
    assert_eq!(s.runtime_state, SessionRuntimeState::Unknown);
    assert!(!s.can_resume && p.resume_command(&s).is_err());
    assert!(!p.delete_session(&s, true).ok && !p.toggle_archive(&s).ok);
    assert!(!p.purge_project(&d, "/tmp", false).ok);
    assert!(
        p.list_data_entries(&p.root_dir())
            .unwrap()
            .iter()
            .all(|e| e.action == "只读" && e.purge_target.is_none())
    );
    doc["record"]["identity"]["createdAt"] = json!(1);
    fs::write(&cache, doc.to_string()).unwrap();
    assert!(scan(&p).sessions[0].title.starts_with("未命名"));
    fs::write(&cache, vec![0; CACHE_LIMIT as usize + 1]).unwrap();
    assert!(!scan(&p).sessions[0].dsh.as_ref().unwrap().cached_title);
    fs::write(&path, frame(header(id, tmp.path()).as_bytes())).unwrap();
    assert_eq!(p.session_preview(&s, 1)[0].text, CHANGED);
    assert!(p.copyable_id(&s).is_none());
}

#[test]
fn newest_generation_conflicts_and_cross_project_duplicates_never_fall_back() {
    let (tmp, p, d) = sample();
    let raw = header("session-a", tmp.path());
    fs::write(
        d.join("session.v4.jsonl"),
        format!("{}{}", raw, prompt("hello")),
    )
    .unwrap();
    fs::write(d.join("session.v04.jsonl"), "not canonical").unwrap();
    let s = scan(&p).sessions.remove(0);
    assert_eq!(p.session_preview(&s, 1)[0].text, "hello");
    for filename in ["session.v10.jsonl.zstd", "session.v4.jsonl.zstd"] {
        let other = d.join(filename);
        fs::write(&other, "new").unwrap();
        assert!(scan(&p).sessions.is_empty());
        assert!(p.copyable_id(&s).is_none());
        fs::remove_file(other).unwrap();
    }
    let duplicate = p.root_dir().join("second/session-a");
    fs::create_dir_all(&duplicate).unwrap();
    fs::write(
        duplicate.join("session.v4.jsonl"),
        header("session-a", Path::new("/elsewhere")),
    )
    .unwrap();
    let result = p.discover_sessions(Some(tmp.path()), &|_| {});
    assert!(result.sessions.is_empty());
    assert!(result.fallback_note.unwrap().contains("ID 冲突 2"));
}

#[test]
fn corrupted_or_oversized_frames_cannot_publish_a_prompt() {
    let (tmp, p, dir) = sample();
    let file = dir.join("session.v4.jsonl.zstd");
    let h = header("session-a", tmp.path());
    let start = frame(h.as_bytes());
    let msg = prompt("never show");
    let mut broken = frame(msg.as_bytes());
    *broken.last_mut().unwrap() ^= 1;
    let mut truncated = frame(msg.as_bytes());
    truncated.pop();
    for payload in [
        broken,
        truncated,
        frame(format!("{}{}\n", msg, "x".repeat(2 * 1024 * 1024)).as_bytes()),
        frame(format!("{}{}", "{\"type\":\"other\"}\n".repeat(128), msg).as_bytes()),
        frame(prompt(&"x".repeat(256 * 1024)).as_bytes()),
    ] {
        fs::write(&file, [start.as_slice(), &payload].concat()).unwrap();
        let s = scan(&p).sessions.remove(0);
        assert_eq!(p.session_preview(&s, 1)[0].role, "提示");
    }
    let seeded = frame(
        h.replace("\"isSeeded\":false", "\"isSeeded\":true")
            .as_bytes(),
    );
    fs::write(&file, [seeded, frame(msg.as_bytes())].concat()).unwrap();
    assert_eq!(p.session_preview(&scan(&p).sessions[0], 1)[0].role, "提示");
    fs::write(
        &file,
        frame(format!("{}{}\n", h, " ".repeat(65536)).as_bytes()),
    )
    .unwrap();
    assert!(scan(&p).sessions.is_empty());
}

#[cfg(unix)]
#[test]
fn links_and_directory_swaps_are_not_followed() {
    use std::os::unix::fs::symlink;
    let (tmp, p, dir) = sample();
    let file = dir.join("session.v4.jsonl");
    fs::write(&file, header("session-a", tmp.path())).unwrap();
    let s = scan(&p).sessions.remove(0);
    let moved = tmp.path().join("other");
    fs::rename(&dir, &moved).unwrap();
    symlink(&moved, &dir).unwrap();
    assert!(p.list_data_entries(&dir).is_err());
    assert!(p.list_data_entries(tmp.path()).is_err());
    assert!(scan(&p).sessions.is_empty());
    assert!(p.copyable_id(&s).is_none());
    fs::remove_file(&dir).unwrap();
    fs::create_dir(&dir).unwrap();
    symlink(moved.join("session.v4.jsonl"), &file).unwrap();
    assert!(scan(&p).sessions.is_empty());
    let other = tmp.path().join("previous");
    fs::rename(p.root_dir(), &other).unwrap();
    symlink(other, p.root_dir()).unwrap();
    assert!(!p.data_root_is_safe());
    assert!(scan(&p).sessions.is_empty());
}

#[test]
fn encoded_ids_and_absent_cwd_do_not_alias_other_records() {
    let (tmp, p, d) = sample();
    let folder = d.with_file_name("~4E2D~D83C~DF0F");
    fs::create_dir_all(&folder).unwrap();
    let mut h: Value = serde_json::from_str(&header("中🌏", tmp.path())).unwrap();
    h.as_object_mut().unwrap().remove("cwd");
    let line = format!("{}\n", h);
    fs::write(
        folder.join("session.v4.jsonl"),
        format!("{}{}", line, prompt("第一条")),
    )
    .unwrap();
    // This header does not belong to the ASCII directory.
    fs::write(d.join("session.v4.jsonl"), line).unwrap();
    let result = scan(&p);
    assert_eq!(result.sessions.len(), 1);
    let s = &result.sessions[0];
    assert_eq!(s.session_id, "中🌏");
    assert_eq!(s.cwd, "");
    assert!(
        p.discover_sessions(Some(tmp.path()), &|_| {})
            .sessions
            .is_empty()
    );
    assert_eq!(p.session_preview(s, 1)[0].text, "第一条");
}

#[test]
fn long_plain_lines_and_incomplete_batch_tails_are_not_displayed() {
    let (tmp, p, d) = sample();
    let file = d.join("session.v4.jsonl");
    let h = header("session-a", tmp.path());
    fs::write(&file, format!("{}{}", " ".repeat(65536), h)).unwrap();
    assert!(scan(&p).sessions.is_empty());
    for body in [
        prompt("unfinished").trim_end().to_owned(),
        prompt(&"z".repeat(270000)),
        format!(
            "{}{}",
            format!(
                "{{\"type\":\"tool/result\",\"other\":\"{}\"}}\n",
                "x".repeat(240000)
            )
            .repeat(5),
            prompt("past limit")
        ),
    ] {
        fs::write(&file, format!("{h}{body}")).unwrap();
        let s = scan(&p).sessions.remove(0);
        assert_eq!(p.session_preview(&s, 1)[0].role, "提示");
    }
    fs::write(&file, format!("{h}{}{}", prompt(" "), prompt("第一段正文"))).unwrap();
    assert_eq!(
        p.session_preview(&scan(&p).sessions[0], 1)[0].text,
        "第一段正文"
    );
}
