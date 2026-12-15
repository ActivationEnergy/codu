#[cfg(unix)]
use chrono::{DateTime, Utc};
#[cfg(unix)]
use serde_json::{Value, json};
#[cfg(unix)]
use std::collections::HashMap;
#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Command;
#[cfg(unix)]
use std::time::SystemTime;
#[cfg(unix)]
use tempfile::TempDir;

#[cfg(unix)]
fn write_executable_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    let mut perms = fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&path, perms).unwrap();
    path
}

#[cfg(unix)]
fn set_file_mtime(path: &Path, rfc3339: &str) {
    let dt = DateTime::parse_from_rfc3339(rfc3339)
        .unwrap()
        .with_timezone(&Utc);
    let file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(SystemTime::from(dt)).unwrap();
}

#[cfg(unix)]
#[test]
fn test_cli_end_to_end_json_plain_query_allow_local_and_smart_sort() {
    let tmp = TempDir::new().unwrap();
    let fake_home = tmp.path().join("home");
    let codex_home = tmp.path().join("codex");
    let agy_home = fake_home.join(".gemini").join("antigravity-cli");
    let claude_home = tmp.path().join("claude");
    let project_cur = tmp.path().join("project-cur");
    let project_other = tmp.path().join("project-other");
    let neutral_cwd = tmp.path().join("neutral-cwd");

    fs::create_dir_all(&codex_home).unwrap();
    fs::create_dir_all(agy_home.join("conversations")).unwrap();
    fs::create_dir_all(&project_cur).unwrap();
    fs::create_dir_all(&project_other).unwrap();
    fs::create_dir_all(&neutral_cwd).unwrap();

    // 1. Seed AGY `.pb + brain` session (oldest timestamp 01:00, cwd = project_cur)
    let pb_path = agy_home.join("conversations").join("agy-pb-1.pb");
    fs::write(&pb_path, b"pb-payload").unwrap();
    let agy_pb_logs = agy_home
        .join("brain")
        .join("agy-pb-1")
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&agy_pb_logs).unwrap();
    fs::write(
        agy_pb_logs.join("transcript.jsonl"),
        format!(
            "{}\n",
            json!({
                "type": "USER_INPUT",
                "created_at": "2026-12-06T01:00:00Z",
                "cwd": project_cur.to_string_lossy(),
                "content": "AGY pb current dir prompt"
            })
        ),
    )
    .unwrap();
    set_file_mtime(&pb_path, "2026-12-06T01:00:00Z");

    // 2. Seed AGY `brain`-only `orphan` session (timestamp 02:00, cwd = project_other)
    let agy_orphan_logs = agy_home
        .join("brain")
        .join("agy-orphan-1")
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&agy_orphan_logs).unwrap();
    fs::write(
        agy_orphan_logs.join("transcript.jsonl"),
        format!(
            "{}\n",
            json!({
                "type": "USER_INPUT",
                "created_at": "2026-12-06T02:00:00Z",
                "cwd": project_other.to_string_lossy(),
                "content": "AGY orphan brain prompt"
            })
        ),
    )
    .unwrap();

    // 3. Seed Claude idle session (timestamp 03:00, cwd = project_other)
    let claude_proj = claude_home.join("projects").join("-tmp-other");
    fs::create_dir_all(&claude_proj).unwrap();
    fs::write(
        claude_proj.join("claude-idle-1.jsonl"),
        format!(
            "{}\n",
            json!({
                "type": "user",
                "sessionId": "claude-idle-1",
                "cwd": project_other.to_string_lossy(),
                "timestamp": "2026-12-06T03:00:00Z",
                "message": { "role": "user", "content": "Claude rust refactor" }
            })
        ),
    )
    .unwrap();

    // 4. Seed Claude running session (newest timestamp 04:00, cwd = project_other)
    fs::write(
        claude_proj.join("claude-run-1.jsonl"),
        format!(
            "{}\n",
            json!({
                "type": "user",
                "sessionId": "claude-run-1",
                "cwd": project_other.to_string_lossy(),
                "timestamp": "2026-12-06T04:00:00Z",
                "message": { "role": "user", "content": "Claude running task" }
            })
        ),
    )
    .unwrap();

    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let fake_agy = write_executable_script(
        &bin_dir,
        "agy",
        r#"#!/bin/sh
if [ "$1" = "conversations" ] && [ "$2" = "list" ]; then
    printf "Saved conversations: 1 (total 10 KB)\n\n"
    printf "ID        SIZE   MODIFIED          STATUS   TITLE\n"
    printf "agy-pb-1  10 KB  2026-12-06 01:00  paused   AGY pb current dir\n"
    exit 0
fi
exit 1
"#,
    );
    let fake_claude = write_executable_script(
        &bin_dir,
        "claude",
        r#"#!/bin/sh
if [ "$1" = "agents" ] && [ "$2" = "--json" ]; then
    printf '[{"sessionId":"claude-run-1","status":"running"}]\n'
    exit 0
fi
exit 1
"#,
    );

    let bin = env!("CARGO_BIN_EXE_codu");
    let base_cmd = |cwd: &Path| {
        let mut cmd = Command::new(bin);
        cmd.current_dir(cwd)
            .env("HOME", &fake_home)
            .env("CODEX_HOME", &codex_home)
            .env("CODEX_BIN", tmp.path().join("no-codex"))
            .env("AGY_HOME", &agy_home)
            .env("AGY_BIN", &fake_agy)
            .env("CLAUDE_HOME", &claude_home)
            .env("CLAUDE_CONFIG_DIR", &claude_home)
            .env("CLAUDE_BIN", &fake_claude);
        cmd
    };

    // A) From neutral cwd (no matching session cwd): falls back to updated desc.
    let neutral_out = base_cmd(&neutral_cwd).args(["--json"]).output().unwrap();
    assert!(
        neutral_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&neutral_out.stderr)
    );
    let neutral_arr: Vec<Value> = serde_json::from_slice(&neutral_out.stdout).unwrap();
    let neutral_ids: Vec<&str> = neutral_arr
        .iter()
        .map(|v| v["session_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        neutral_ids,
        vec!["claude-run-1", "claude-idle-1", "agy-orphan-1", "agy-pb-1"]
    );
    assert!(neutral_arr.iter().all(|v| v["is_current_dir"] == false));

    // B) From project_cur: smart sort pins `agy-pb-1` (oldest 01:00) ahead of newer sessions!
    let cur_out = base_cmd(&project_cur).args(["--json"]).output().unwrap();
    assert!(cur_out.status.success());
    let cur_arr: Vec<Value> = serde_json::from_slice(&cur_out.stdout).unwrap();
    let cur_ids: Vec<&str> = cur_arr
        .iter()
        .map(|v| v["session_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        cur_ids,
        vec!["agy-pb-1", "claude-run-1", "claude-idle-1", "agy-orphan-1"]
    );

    let by_id: HashMap<&str, &Value> = cur_arr
        .iter()
        .map(|v| (v["session_id"].as_str().unwrap(), v))
        .collect();

    // Verify new JSON fields + preserved legacy keys
    let agy_pb = by_id["agy-pb-1"];
    assert_eq!(agy_pb["source"], "agy");
    assert_eq!(agy_pb["state"], "local");
    assert_eq!(agy_pb["status"], "paused");
    assert_eq!(agy_pb["runtime_state"], "idle");
    assert_eq!(agy_pb["can_resume"], true);
    assert_eq!(agy_pb["deletable"], true);
    assert_eq!(agy_pb["delete_mode"], "official");
    assert!(!agy_pb["delete_reason"].as_str().unwrap().is_empty());
    assert_eq!(agy_pb["is_current_dir"], true);
    assert_eq!(agy_pb["title"], "AGY pb current dir");

    let agy_orphan = by_id["agy-orphan-1"];
    assert_eq!(agy_orphan["source"], "agy");
    assert_eq!(agy_orphan["state"], "orphan");
    assert_eq!(agy_orphan["status"], "orphan");
    assert_eq!(agy_orphan["runtime_state"], "orphan");
    assert_eq!(agy_orphan["can_resume"], false);
    assert_eq!(agy_orphan["deletable"], false);
    assert_eq!(agy_orphan["delete_mode"], "needs_local_flag");
    assert_eq!(agy_orphan["is_current_dir"], false);

    let claude_idle = by_id["claude-idle-1"];
    assert_eq!(claude_idle["source"], "claude");
    assert_eq!(claude_idle["runtime_state"], "idle");
    assert_eq!(claude_idle["can_resume"], true);
    assert_eq!(claude_idle["deletable"], false);
    assert_eq!(claude_idle["delete_mode"], "needs_local_flag");
    assert_eq!(claude_idle["is_current_dir"], false);

    let claude_run = by_id["claude-run-1"];
    assert_eq!(claude_run["source"], "claude");
    assert_eq!(claude_run["runtime_state"], "running");
    assert_eq!(claude_run["can_resume"], true);
    assert_eq!(claude_run["deletable"], false);
    assert_eq!(claude_run["delete_mode"], "blocked_running");
    assert_eq!(claude_run["is_current_dir"], false);

    // C) --allow-local-delete unlocks local delete for orphan & claude-idle, NOT claude-run
    let allow_out = base_cmd(&project_cur)
        .args(["--json", "--allow-local-delete"])
        .output()
        .unwrap();
    assert!(allow_out.status.success());
    let allow_arr: Vec<Value> = serde_json::from_slice(&allow_out.stdout).unwrap();
    let allow_by_id: HashMap<&str, &Value> = allow_arr
        .iter()
        .map(|v| (v["session_id"].as_str().unwrap(), v))
        .collect();
    assert_eq!(allow_by_id["agy-pb-1"]["delete_mode"], "official");
    assert_eq!(allow_by_id["agy-pb-1"]["deletable"], true);
    assert_eq!(allow_by_id["agy-orphan-1"]["delete_mode"], "local");
    assert_eq!(allow_by_id["agy-orphan-1"]["deletable"], true);
    assert_eq!(allow_by_id["claude-idle-1"]["delete_mode"], "local");
    assert_eq!(allow_by_id["claude-idle-1"]["deletable"], true);
    assert_eq!(
        allow_by_id["claude-run-1"]["delete_mode"],
        "blocked_running"
    );
    assert_eq!(allow_by_id["claude-run-1"]["deletable"], false);

    // D) --plain 9-column TSV output & normalized runtime_state in column 3
    let plain_out = base_cmd(&project_cur).args(["--plain"]).output().unwrap();
    assert!(plain_out.status.success());
    let plain_text = String::from_utf8(plain_out.stdout).unwrap();
    let lines: Vec<&str> = plain_text.lines().collect();
    assert_eq!(lines.len(), 5);
    assert_eq!(
        lines[0],
        "SOURCE\tSTATE\tSTATUS\tUPDATED\tSESSION_ID\tSIZE\tNAME / INTRO\tCWD\tDELETABLE"
    );
    let r1: Vec<&str> = lines[1].split('\t').collect();
    assert_eq!(r1.len(), 9);
    assert_eq!(r1[0], "agy");
    assert_eq!(r1[2], "idle"); // normalized runtime_state, not raw "paused"
    assert_eq!(r1[4], "agy-pb-1");
    assert_eq!(r1[8], "official");

    let r2: Vec<&str> = lines[2].split('\t').collect();
    assert_eq!(r2[4], "claude-run-1");
    assert_eq!(r2[2], "running");
    assert_eq!(r2[8], "blocked_running");

    let r3: Vec<&str> = lines[3].split('\t').collect();
    assert_eq!(r3[4], "claude-idle-1");
    assert_eq!(r3[2], "idle");
    assert_eq!(r3[8], "needs_local_flag");

    let r4: Vec<&str> = lines[4].split('\t').collect();
    assert_eq!(r4[4], "agy-orphan-1");
    assert_eq!(r4[2], "orphan");
    assert_eq!(r4[8], "needs_local_flag");

    // --plain --source agy --allow-local-delete retains only AGY rows and flips orphan to local
    let plain_agy_allow = base_cmd(&project_cur)
        .args(["--plain", "--source", "agy", "--allow-local-delete"])
        .output()
        .unwrap();
    assert!(plain_agy_allow.status.success());
    let plain_agy_text = String::from_utf8(plain_agy_allow.stdout).unwrap();
    let plain_agy_lines: Vec<&str> = plain_agy_text.lines().collect();
    assert_eq!(plain_agy_lines.len(), 3);
    assert_eq!(plain_agy_lines[1].split('\t').nth(8), Some("official"));
    assert_eq!(plain_agy_lines[2].split('\t').nth(4), Some("agy-orphan-1"));
    assert_eq!(plain_agy_lines[2].split('\t').nth(8), Some("local"));

    // E) -q / --query filtering (src:, multi-term, del:可删, cwd:., and non-TTY default TSV)
    let q_claude = base_cmd(&project_cur)
        .args(["--json", "-q", "src:claude"])
        .output()
        .unwrap();
    assert!(q_claude.status.success());
    let q_claude_arr: Vec<Value> = serde_json::from_slice(&q_claude.stdout).unwrap();
    let q_claude_ids: Vec<&str> = q_claude_arr
        .iter()
        .map(|v| v["session_id"].as_str().unwrap())
        .collect();
    assert_eq!(q_claude_ids, vec!["claude-run-1", "claude-idle-1"]);

    let q_multi = base_cmd(&project_cur)
        .args(["--json", "--query", "rust status:idle"])
        .output()
        .unwrap();
    assert!(q_multi.status.success());
    let q_multi_arr: Vec<Value> = serde_json::from_slice(&q_multi.stdout).unwrap();
    assert_eq!(q_multi_arr.len(), 1);
    assert_eq!(q_multi_arr[0]["session_id"], "claude-idle-1");

    let q_del_default = base_cmd(&project_cur)
        .args(["--json", "-q", "del:可删"])
        .output()
        .unwrap();
    assert!(q_del_default.status.success());
    let q_del_default_arr: Vec<Value> = serde_json::from_slice(&q_del_default.stdout).unwrap();
    assert_eq!(q_del_default_arr.len(), 1);
    assert_eq!(q_del_default_arr[0]["session_id"], "agy-pb-1");

    let q_del_allow = base_cmd(&project_cur)
        .args(["--json", "--allow-local-delete", "-q", "del:可删"])
        .output()
        .unwrap();
    assert!(q_del_allow.status.success());
    let q_del_allow_arr: Vec<Value> = serde_json::from_slice(&q_del_allow.stdout).unwrap();
    let q_del_allow_ids: Vec<&str> = q_del_allow_arr
        .iter()
        .map(|v| v["session_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        q_del_allow_ids,
        vec!["agy-pb-1", "claude-idle-1", "agy-orphan-1"]
    );

    // Non-TTY default (without --json or --plain) uses TSV + -q + smart sort
    let nontty_cwd = base_cmd(&project_cur)
        .args(["-q", "cwd:."])
        .output()
        .unwrap();
    assert!(nontty_cwd.status.success());
    let nontty_text = String::from_utf8(nontty_cwd.stdout).unwrap();
    let nontty_lines: Vec<&str> = nontty_text.lines().collect();
    assert_eq!(nontty_lines.len(), 2);
    assert!(nontty_lines[0].ends_with("\tDELETABLE"));
    assert!(nontty_lines[1].contains("agy-pb-1"));
}

#[cfg(unix)]
#[test]
fn test_cli_custom_agy_home_and_claude_home_isolation() {
    let tmp = TempDir::new().unwrap();
    let fake_home = tmp.path().join("home");
    let codex_home = tmp.path().join("codex");
    let custom_agy_home = tmp.path().join("custom-agy");
    let custom_claude_home = tmp.path().join("custom-claude");
    let mismatched_claude_config = tmp.path().join("other-claude-config");

    fs::create_dir_all(&fake_home).unwrap();
    fs::create_dir_all(&codex_home).unwrap();
    fs::create_dir_all(custom_agy_home.join("conversations")).unwrap();
    fs::create_dir_all(&mismatched_claude_config).unwrap();

    // Seed AGY `.pb + brain` in custom AGY_HOME (mismatched with HOME/.gemini/antigravity-cli)
    fs::write(
        custom_agy_home
            .join("conversations")
            .join("agy-custom-1.pb"),
        b"pb",
    )
    .unwrap();
    let agy_logs = custom_agy_home
        .join("brain")
        .join("agy-custom-1")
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
                "content": "Custom AGY session"
            })
        ),
    )
    .unwrap();

    // Seed Claude session in custom CLAUDE_HOME (mismatched with CLAUDE_CONFIG_DIR)
    let claude_proj = custom_claude_home.join("projects").join("-tmp-custom");
    fs::create_dir_all(&claude_proj).unwrap();
    fs::write(
        claude_proj.join("claude-custom-1.jsonl"),
        format!(
            "{}\n",
            json!({
                "type": "user",
                "sessionId": "claude-custom-1",
                "cwd": "/tmp/custom",
                "timestamp": "2026-12-06T02:00:00Z",
                "message": { "role": "user", "content": "Custom Claude session" }
            })
        ),
    )
    .unwrap();

    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let agy_invoked = tmp.path().join("agy-invoked");
    let claude_invoked = tmp.path().join("claude-invoked");
    let sentinel_agy = write_executable_script(
        &bin_dir,
        "agy",
        &format!("#!/bin/sh\ntouch \"{}\"\nexit 0\n", agy_invoked.display()),
    );
    let sentinel_claude = write_executable_script(
        &bin_dir,
        "claude",
        &format!(
            "#!/bin/sh\ntouch \"{}\"\nexit 0\n",
            claude_invoked.display()
        ),
    );

    let bin = env!("CARGO_BIN_EXE_codu");
    let out = Command::new(bin)
        .args(["--json", "--verbose"])
        .env("HOME", &fake_home)
        .env("CODEX_HOME", &codex_home)
        .env("CODEX_BIN", tmp.path().join("no-codex"))
        .env("AGY_HOME", &custom_agy_home)
        .env("AGY_BIN", &sentinel_agy)
        .env("CLAUDE_HOME", &custom_claude_home)
        .env("CLAUDE_CONFIG_DIR", &mismatched_claude_config)
        .env("CLAUDE_BIN", &sentinel_claude)
        .output()
        .unwrap();

    assert!(out.status.success());
    assert!(
        !agy_invoked.exists(),
        "agy CLI must NOT be called when AGY_HOME != default root"
    );
    assert!(
        !claude_invoked.exists(),
        "claude CLI must NOT be called when CLAUDE_HOME != CLAUDE_CONFIG_DIR"
    );

    let stderr_text = String::from_utf8_lossy(&out.stderr);
    assert!(stderr_text.contains("AGY"), "stderr was: {stderr_text}");
    assert!(
        stderr_text.contains("CLAUDE_CONFIG_DIR"),
        "stderr was: {stderr_text}"
    );

    let arr: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    let by_id: HashMap<&str, &Value> = arr
        .iter()
        .map(|v| (v["session_id"].as_str().unwrap(), v))
        .collect();

    let agy = by_id["agy-custom-1"];
    assert_eq!(agy["runtime_state"], "unknown");
    assert_eq!(agy["can_resume"], false);
    assert_eq!(agy["deletable"], false);
    assert_eq!(agy["delete_mode"], "unavailable");

    let claude = by_id["claude-custom-1"];
    assert_eq!(claude["runtime_state"], "unknown");
    assert_eq!(claude["can_resume"], false);
    assert_eq!(claude["deletable"], false);
    assert_eq!(claude["delete_mode"], "needs_local_flag");

    // Even with --allow-local-delete, mismatched AGY .pb session remains unavailable
    let allow_out = Command::new(bin)
        .args(["--json", "--allow-local-delete"])
        .env("HOME", &fake_home)
        .env("CODEX_HOME", &codex_home)
        .env("CODEX_BIN", tmp.path().join("no-codex"))
        .env("AGY_HOME", &custom_agy_home)
        .env("AGY_BIN", &sentinel_agy)
        .env("CLAUDE_HOME", &custom_claude_home)
        .env("CLAUDE_CONFIG_DIR", &mismatched_claude_config)
        .env("CLAUDE_BIN", &sentinel_claude)
        .output()
        .unwrap();
    assert!(allow_out.status.success());
    assert!(!agy_invoked.exists());
    assert!(!claude_invoked.exists());

    let allow_arr: Vec<Value> = serde_json::from_slice(&allow_out.stdout).unwrap();
    let allow_by_id: HashMap<&str, &Value> = allow_arr
        .iter()
        .map(|v| (v["session_id"].as_str().unwrap(), v))
        .collect();
    assert_eq!(allow_by_id["agy-custom-1"]["delete_mode"], "unavailable");
    assert_eq!(allow_by_id["agy-custom-1"]["deletable"], false);
    assert_eq!(allow_by_id["claude-custom-1"]["delete_mode"], "local");
    assert_eq!(allow_by_id["claude-custom-1"]["deletable"], true);
}
