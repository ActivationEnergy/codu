use serde_json::{Value, json};
use std::fs;
use std::process::Command;
use tempfile::TempDir;

#[test]
fn dsh_is_explicit_read_only_and_composes_with_the_existing_cli() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let home = root.join("offline");
    let project = home.join("sessions/work");
    let work = root.join("项目");
    let other = root.join("other");
    let agy = root.join("agy");
    fs::create_dir_all(agy.join("brain/example")).unwrap();
    fs::create_dir_all(&work).unwrap();
    fs::create_dir_all(&other).unwrap();
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_codu"))
            .args(args)
            .env("HOME", root)
            .env("DSH_HOME", &home)
            .env("CODEX_HOME", root.join("no-codex"))
            .env("CODEX_BIN", root.join("no-bin"))
            .env("AGY_HOME", &agy)
            .env("CLAUDE_HOME", root.join("no-claude"))
            .current_dir(&work)
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", out.stderr);
        (
            String::from_utf8(out.stdout).unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    };
    let (empty, note) = run(&["--source", "dsh", "--json"]);
    assert_eq!(empty.trim(), "[]");
    assert!(note.contains("DSH_HOME") && !home.exists());
    for (id, cwd) in [("session-here", &work), ("session-away", &other)] {
        let dir = project.join(id);
        fs::create_dir_all(&dir).unwrap();
        let data = format!(
            "{}\n",
            json!({"type":"session","version":4,"id":id,"createdAt":123456,"isSeeded":false,"delegationDepth":0,"cwd":cwd})
        );
        fs::write(
            dir.join("session.v4.jsonl.zstd"),
            zstd::encode_all(data.as_bytes(), 1).unwrap(),
        )
        .unwrap();
    }
    let (default, note) = run(&["--json", "-q", "src:dsh"]);
    assert!(note.is_empty());
    assert_eq!(default.trim(), "[]");
    let (data, err) = run(&[
        "--source",
        "agy",
        "--source",
        "dsh",
        "--source",
        "dsh",
        "--json",
        "--allow-local-delete",
    ]);
    let rows: Vec<Value> = serde_json::from_str(&data).unwrap();
    assert!(err.is_empty());
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["session_id"], "session-here");
    for row in rows.iter().filter(|r| r["source"] == "dsh") {
        assert_eq!(row["runtime_state"], "unknown");
        assert_eq!(row["can_resume"], false);
        assert_eq!(row["delete_mode"], "unavailable");
        assert_eq!(row["deletable"], false);
        assert!(row.get("dsh").is_none());
    }
    let (tsv, _) = run(&[
        "--source",
        "dsh",
        "--plain",
        "-q",
        "src:dsh cwd:. del:unavailable",
        ".",
    ]);
    assert_eq!(tsv.lines().count(), 2);
    let row: Vec<_> = tsv.lines().nth(1).unwrap().split('\t').collect();
    assert_eq!(row.len(), 9);
    assert_eq!(row[4], "session-here");
    assert_eq!(row[8], "unavailable");
    let (data, _) = run(&[
        "--source",
        "dsh",
        "--json",
        "--allow-local-delete",
        "-q",
        "del:ok",
    ]);
    assert_eq!(data.trim(), "[]");
    fs::write(
        project.join("session-away/session.v10.jsonl"),
        "unsupported",
    )
    .unwrap();
    let (data, err) = run(&["--source", "dsh", "--json"]);
    assert_eq!(serde_json::from_str::<Vec<Value>>(&data).unwrap().len(), 1);
    assert!(err.contains("不兼容 1"));
}
