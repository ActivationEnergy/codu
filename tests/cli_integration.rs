use serde_json::json;
use std::fs;
use std::process::Command;
use tempfile::TempDir;

#[test]
fn test_cli_plain_json_and_source_filtering() {
    let tmp = TempDir::new().unwrap();
    let codex_home = tmp.path().join("codex");
    let agy_home = tmp.path().join("agy");
    let claude_home = tmp.path().join("claude");

    // Seed one AGY session
    let agy_logs = agy_home
        .join("brain")
        .join("agy-sid-1")
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&agy_logs).unwrap();
    fs::write(
        agy_logs.join("transcript.jsonl"),
        format!(
            "{}\n",
            json!({
                "type": "USER_INPUT",
                "created_at": "2026-12-06T01:00:00Z",
                "content": "AGY integration test prompt"
            })
        ),
    )
    .unwrap();

    // Seed one Claude session
    let claude_proj = claude_home.join("projects").join("-tmp-demo");
    fs::create_dir_all(&claude_proj).unwrap();
    fs::write(
        claude_proj.join("claude-sid-1.jsonl"),
        format!(
            "{}\n",
            json!({
                "type": "user",
                "sessionId": "claude-sid-1",
                "cwd": "/tmp/demo",
                "timestamp": "2026-12-06T02:00:00Z",
                "message": { "role": "user", "content": "Claude integration test prompt" }
            })
        ),
    )
    .unwrap();

    fs::create_dir_all(&codex_home).unwrap();

    let bin = env!("CARGO_BIN_EXE_codu");

    // Test --json across all providers (no codex binary so codex falls back cleanly to empty)
    let json_out = Command::new(bin)
        .args(["--json"])
        .env("CODEX_HOME", &codex_home)
        .env("CODEX_BIN", tmp.path().join("no-codex"))
        .env("AGY_HOME", &agy_home)
        .env("CLAUDE_HOME", &claude_home)
        .output()
        .expect("codu --json should run");
    assert!(json_out.status.success(), "stderr: {}", String::from_utf8_lossy(&json_out.stderr));
    let parsed: serde_json::Value = serde_json::from_slice(&json_out.stdout).unwrap();
    let arr = parsed.as_array().unwrap();
    assert_eq!(arr.len(), 2);
    // Sorted by updated desc -> claude (02:00) before agy (01:00)
    assert_eq!(arr[0]["source"], "claude");
    assert_eq!(arr[0]["session_id"], "claude-sid-1");
    assert_eq!(arr[1]["source"], "agy");
    assert_eq!(arr[1]["session_id"], "agy-sid-1");

    // Test --plain with --source agy
    let plain_out = Command::new(bin)
        .args(["--plain", "--source", "agy"])
        .env("CODEX_HOME", &codex_home)
        .env("CODEX_BIN", tmp.path().join("no-codex"))
        .env("AGY_HOME", &agy_home)
        .env("CLAUDE_HOME", &claude_home)
        .output()
        .expect("codu --plain --source agy should run");
    assert!(plain_out.status.success());
    let text = String::from_utf8(plain_out.stdout).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2);
    assert!(lines[0].starts_with("SOURCE\tSTATE\tSTATUS\t"));
    assert!(lines[1].starts_with("agy\t"));
    assert!(lines[1].contains("agy-sid-1"));
}
