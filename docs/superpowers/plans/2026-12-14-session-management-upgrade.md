# `codu` Session Management Upgrade Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Upgrade `codu` across Codex, AGY (`agy`), and Claude Code with normalized runtime states, Scheme A deletability policies with fail-closed live checks, smart current-directory-first sorting, multi-keyword/prefix search, bounded conversation previews, and post-resume/manual refresh.

**Architecture:** Extend the existing synchronous multi-threaded Rust architecture (`src/fs_util.rs`, `src/models.rs`, `src/providers/{mod,codex,agy,claude}.rs`, `src/tui.rs`, `src/output.rs`, `src/cli.rs`, `src/main.rs`) with zero new crate dependencies. Centralize session ID validation, bounded line/window reading, and single-source-of-truth delete policy evaluation in `fs_util`/`models`, enforce root-consistency and adaptive fail-closed live re-checks inside each provider, and keep `TuiApp::handle_key` pure via pending action slots (`pending_resume`, `pending_refresh`).

**Tech Stack:** Rust (2024 edition, 1.88+), `clap`, `ratatui`, `crossterm`, `serde`/`serde_json`, `tungstenite`, `chrono`, `unicode-width`, `tempfile` (dev).

**Spec:** `docs/superpowers/specs/2026-12-14-session-management-upgrade-design.md`

## Global Constraints

- Zero new third-party dependencies in `Cargo.toml`; keep synchronous `std::thread` concurrency (no `tokio`).
- All external commands use `std::process::Command` argument arrays (no shell interpolation): non-interactive commands set `.stdin(Stdio::null())`, `NO_COLOR=1`, remove `FORCE_COLOR`/`CLICOLOR_FORCE`, drain `stdout`/`stderr` in separate threads, and never mix `stderr` into structured output parsing; Codex temp `app-server` uses `Stdio::piped()`; interactive `resume` inherits terminal stdio.
- Status probe commands use timeout `min(5s, CODU_TIMEOUT)`; pre-delete live re-checks use timeout `min(3s, CODU_TIMEOUT)` with adaptive `REPROBE_TTL = 2s` inside batches.
- Data root consistency (`canonical_directory`) is a mandatory precondition for ALL AGY and Claude official CLI calls (`list`, `clean`, `agents`, `purge`, `resume`).
- `is_safe_session_id` is enforced at discovery and before every delete/archive/resume/preview action.
- Never allow `A` (yes-to-all) when a delete batch contains local targets, any `Unknown` runtime state target (official or local), or any hidden marked targets.
- Preserve all existing `--json` field names and `--plain` TSV columns 1–8 (append `DELETABLE` as column 9; column 3 `STATUS` outputs normalized `runtime_state`).
- Git commits use `Author` & `Committer`: `ActivationEnergy <244162811+ActivationEnergy@users.noreply.github.com>`. Keep `AGENTS.md` untracked and ignored via `.git/info/exclude` (do not commit unrelated `.gitignore` changes).

## Review Focus

- **Overlapping UTF-8 / truncated tail lines in `session_preview`**: seeking to `file_len - 512 KiB` mid-multibyte Chinese character must never return `InvalidData` or duplicate the first user message when `first_user` sits within the tail window (pinned in Task 1 & Task 2/3/4 preview tests).
- **AGY prefix collision on disk (`<UUID>.backup.pb`)**: both when `<UUID>.pb` still exists and when `<UUID>.pb` disappeared before delete, `AgyProvider` must refuse `agy conversations clean` rather than deleting the backup file (pinned in Task 3 tests).
- **Incomplete probe parsing masquerading as `Idle`**: `agy conversations list` with 1 corrupt data row or `claude agents --json` with 1 active object missing `sessionId` must degrade unmatched sessions to `Unknown` while preserving any extracted `Running` IDs (pinned in Task 3 & Task 4 tests).
- **Hidden marked sessions across filter/search**: marking sessions in Project A, searching Project B, and pressing `d` must never auto-confirm even if `delete_confirm_all` is true, and must display the hidden count + target preview (pinned in Task 5 tests).
- **Custom `CLAUDE_HOME` without matching `CLAUDE_CONFIG_DIR` in Data view `purge`**: even if `codu` was started with another `DIRECTORY`, `ClaudeProvider::purge_project` must refuse both `--dry-run` and `--yes` on root mismatch and fail-closed if live `claude agents --json` shows a running session in the target project (pinned in Task 4 tests).

---

### Task 1: Core Safety Utilities, Bounded Readers, and Data Model

**Files:**
- Modify: `src/fs_util.rs`
- Modify: `src/models.rs`
- Modify (temporary compile-fix for new `Session`/`ActionResult`/`filter_and_sort_sessions` fields): `src/providers/codex.rs`, `src/providers/agy.rs`, `src/providers/claude.rs`, `src/output.rs`, `src/tui.rs`, `src/main.rs`

**Interfaces:**
- Produces in `src/fs_util.rs`:
  - `pub fn is_safe_session_id(id: &str) -> bool`
  - `pub fn strip_ansi_csi(input: &str) -> String`
  - `pub fn for_each_bounded_line<F>(path: &Path, max_line_bytes: usize, f: F) -> std::io::Result<()> where F: FnMut(&[u8]) -> bool`
  - `pub fn read_bounded_preview_lines(path: &Path) -> std::io::Result<BoundedPreviewLines>` where `pub struct BoundedPreviewLines { pub head: Vec<(u64, Vec<u8>)>, pub tail: Vec<(u64, Vec<u8>)> }`
  - `pub struct SessionTableLayout { pub updated_width: usize, pub title_width: usize, pub cwd_width: usize }`
  - `pub fn session_table_layout(terminal_width: usize) -> SessionTableLayout`
  - `pub fn compact_session_size_summary(sessions: &[Session]) -> String`
- Produces in `src/models.rs`:
  - `pub enum SessionRuntimeState { Running, Idle, Archived, Orphan, Unknown }` with `as_str(&self) -> &'static str`, `priority_rank(&self) -> u8` (`Running=4 .. Unknown=0`)
  - `pub enum DeleteMode { Official, Local, BlockedRunning, NeedsLocalFlag, Unavailable }` with `as_str(&self) -> &'static str`, `tui_label(&self) -> &'static str`, `priority_rank(&self) -> u8` (`Official=4 .. Unavailable=0`), `is_deletable(&self) -> bool`
  - `pub struct DeleteAssessment { pub mode: DeleteMode, pub reason: String }`
  - `pub struct PreviewMessage { pub role: String, pub text: String }`
  - `pub enum QuickFilter { All, CurrentDir, Deletable, Running }` with `label(&self) -> &'static str`, `next(self) -> Self`
  - `pub struct ActionResult { pub ok: bool, pub detail: String, pub updated_session: Option<Session> }` with `ok(detail)`, `err(detail)`, `ok_updated(detail, session)`
  - Extended `Session` fields: `runtime_state`, `can_resume`, `has_official_delete`, `has_local_delete`, `is_current_dir`
  - `pub fn evaluate_delete_policy(session: &Session, allow_local_delete: bool) -> DeleteAssessment`
  - `pub fn annotate_current_dir(sessions: &mut [Session], launch_cwd: Option<&Path>)`
  - Extended `SortKey { Smart, Status, Delete, Size, Updated, Title, Cwd, Source }`
  - Updated `pub fn filter_and_sort_sessions(sessions: &[Session], source_filter: Option<ProviderKind>, quick_filter: QuickFilter, query: &str, sort_key: SortKey, descending: bool, allow_local_delete: bool) -> Vec<Session>`

- [ ] **Step 1: Write failing unit tests in `src/fs_util.rs` and `src/models.rs`**

Add unit tests covering:
- `test_is_safe_session_id`: accepts UUIDs, `agent-abc123`, `conv_1`; rejects `""`, `"-x"`, `"--older-than=0s"`, `".hidden"`, `".."`, `"a/b"`, `"a\\b"`, `"a b"`, `"a\0b"`, `"a\nb"`.
- `test_strip_ansi_csi`: strips `\x1b[32mrunning\x1b[0m` to `"running"`.
- `test_for_each_bounded_line_skips_oversized_lines`: writes a normal line, a 700 KiB single line, and another normal line; asserts `for_each_bounded_line(path, 64 * 1024, ...)` yields both normal lines and skips the oversized line without error.
- `test_read_bounded_preview_lines_small_and_large_utf8`:
  - Small file (`<= 512 KiB`): single pass returns lines in `head` and empty `tail` (or exact non-overlapping offsets).
  - Large file (`> 1.3 MiB`) containing multibyte Chinese text across the `file_len - 512 KiB` boundary and a `> 300 KiB` oversized line: succeeds without UTF-8 error, skips the oversized line, returns valid head lines and tail lines with exact byte offsets; also test a file ending in a `600 KiB` single line falling back to a second `512 KiB` chunk (`<= 1.25 MiB` total read).
- `test_session_table_layout_responsive`: verifies `width=100` (`updated=16`, `cwd>=12`), `width=80` (`updated=11`, `title>=14`, `cwd>=10`), `width=70` (`updated=11`, `cwd=0`, `title>=14`), `width=58` (`updated=0`, `cwd=0`, `title>=12`).
- `test_evaluate_delete_policy_scheme_a`: verifies invalid ID → `Unavailable`; `Running` → `BlockedRunning`; `has_official_delete` → `Official` (with unknown-state note when `Unknown`); `has_local_delete` + `allow_local_delete=true` → `Local` (with unknown-state note when `Unknown`); `has_local_delete` + `false` → `NeedsLocalFlag`; neither → `Unavailable`.
- `test_smart_sort_and_priority_polarity`: verifies `SortKey::Smart` pins `is_current_dir=true` first in both `desc=true` and `desc=false` while ordering intra-group by `updated`, and falls back to global `updated` when no current-dir session exists; verifies `SortKey::Status` (`desc=true`) puts `Running` first and `Unknown` last; verifies `SortKey::Delete` (`desc=true`) puts `Official` first and `Unavailable` last.
- `test_multi_term_and_prefix_search`: verifies space-separated `AND` matching, `src:agy`, `status:active` NOT matching idle Codex (`state="active", runtime_state=Idle`), `state:active` matching Codex `state`, `del:可删` matching `Official|Local` and NOT matching `Unavailable` (`不可删`), `del:不可删` matching only `Unavailable`, `cwd:~/...` matching `shorten_home`, `cwd:.` matching `is_current_dir`, empty prefix `src:` / `del:` acting as no-op, and `https://example.com` falling through to plain search.

- [ ] **Step 2: Run unit tests to verify they fail to compile**

Run: `cargo test --lib fs_util::tests models::tests`
Expected: FAIL (missing symbols/fields).

- [ ] **Step 3: Implement utilities in `src/fs_util.rs` and models in `src/models.rs`, and update compile sites**

Key implementation notes:
- `for_each_bounded_line` uses `BufReader::fill_buf` / `consume` with a `skipping: bool` flag so oversized lines never grow `Vec<u8>` beyond `max_line_bytes`.
- `read_bounded_preview_lines` checks `symlink_metadata` (rejects symlinks/non-files), caps each line at `256 KiB`, reads single pass when `len <= 512 KiB`, otherwise head `256 KiB` + tail `512 KiB` (+ at most 1 extra `512 KiB` chunk if tail yielded 0 valid lines, `1.25 MiB` total hard cap), splitting on raw `b'\n'` and recording absolute byte offsets.
- Update existing `Session` / `ActionResult` / `filter_and_sort_sessions` call sites in `codex.rs`, `agy.rs`, `claude.rs`, `output.rs`, `tui.rs`, `main.rs` with minimal defaults so the whole workspace compiles cleanly before provider/TUI tasks.

- [ ] **Step 4: Run full test suite to verify Task 1 passes**

Run: `cargo test`
Expected: PASS (all new and existing tests green).

- [ ] **Step 5: Commit Task 1**

```bash
git add src/fs_util.rs src/models.rs src/providers/ src/output.rs src/tui.rs src/main.rs
git commit -m "feat: add session safety validators, bounded readers, and upgraded session model"
```

---

### Task 2: Provider Trait Extensions & `CodexProvider` Upgrade

**Files:**
- Modify: `src/providers/mod.rs`
- Modify: `src/providers/codex.rs`

**Interfaces:**
- Consumes: `is_safe_session_id`, `for_each_bounded_line`, `read_bounded_preview_lines`, `SessionRuntimeState`, `PreviewMessage`, `ActionResult` from Task 1.
- Produces in `src/providers/mod.rs`:
  - `Provider::session_preview(&self, _session: &Session, _max_messages: usize) -> Vec<PreviewMessage>`
  - `Provider::delete_sessions(&self, sessions: &[Session], allow_local_delete: bool) -> Vec<ActionResult>`
  - `pub(crate) struct CommandOutput { pub success: bool, pub exit_code: Option<i32>, pub stdout: String, pub stderr: String }`
  - `pub(crate) fn run_noninteractive_command(bin: &Path, args: &[&str], timeout: Duration) -> Result<CommandOutput, String>`
  - `pub(crate) fn probe_timeout(timeout: Duration) -> Duration` (`timeout.min(Duration::from_secs(5))`)
  - `pub(crate) fn reprobe_timeout(timeout: Duration) -> Duration` (`timeout.min(Duration::from_secs(3))`)
  - `pub(crate) const REPROBE_TTL: Duration = Duration::from_secs(2);`

- [ ] **Step 1: Write failing tests in `src/providers/codex.rs`**

Add/update tests covering:
- `test_codex_conservative_runtime_state_mapping`:
  - shared app-server: `active` / `active:waitingOnApproval` → `Running`; `archived` → `Archived`; `idle` → `Idle`; `notLoaded` → `Unknown`; `systemError` → `Unknown`.
  - temporary stdio app-server: `notLoaded` / `idle` → `Unknown` (`active` → `Running`, `archived` → `Archived`).
  - local JSONL fallback: `active` → `Unknown`, `archived` → `Archived`; rejects unsafe session IDs (`--bad`, `../escape`); skips oversized `> 512 KiB` JSONL line without OOM.
- `test_codex_shared_websocket_lists_and_deletes_without_retry` (updated) + `test_codex_delete_blocks_running_and_toctou_thread_read`:
  - verifies `idle` session deletes via `thread/read` (`includeTurns: false`) → `thread/delete`, and timeout after `thread/delete` never retries;
  - verifies `thread/read` returning `method not found` still proceeds to `thread/delete`;
  - verifies `thread/read` returning `status.type == "active"` aborts before `thread/delete`;
  - verifies `session.runtime_state == Running` is rejected immediately without network/CLI call;
  - verifies `toggle_archive` rejects `Running` and unsafe session IDs.
- `test_codex_session_preview_bounded_and_filters_injected`: creates a `> 700 KiB` JSONL with injected `# AGENTS.md` prefix, first user prompt, oversized `300 KiB` line, and recent user/assistant turns; asserts `session_preview(session, 6)` returns first user prompt + recent turns without duplicates or injected text.

- [ ] **Step 2: Run Codex tests to verify they fail**

Run: `cargo test --lib providers::codex::tests`
Expected: FAIL on new assertions.

- [ ] **Step 3: Implement shared `Provider` trait methods in `src/providers/mod.rs` and upgrade `src/providers/codex.rs`**

Key implementation notes:
- `run_noninteractive_command`: spawns with `.stdin(Stdio::null())`, `.stdout(Stdio::piped())`, `.stderr(Stdio::piped())`, `.env("NO_COLOR", "1")`, `.env_remove("FORCE_COLOR")`, `.env_remove("CLICOLOR_FORCE")`, drains stdout and stderr on two independent threads, kills + waits on timeout.
- `CodexProvider::query_app_server` takes `is_shared: bool` so only shared `app-server` `idle` maps to `SessionRuntimeState::Idle`; temp stdio `idle`/`notLoaded`/`systemError` all map to `Unknown`.
- `CodexProvider::delete_session`: validates `is_safe_session_id` and `!= Running`; on connected shared socket, calls `thread/read` first (abort on `active`, ignore JSON-RPC error `-32601` / `"method not found"`), then sends `thread/delete` with no post-send retry.
- `CodexProvider::read_session_jsonl` and `load_session_index` use `for_each_bounded_line(path, 512 * 1024, ...)`.
- `CodexProvider::session_preview` uses `read_bounded_preview_lines` and deduplicates by absolute byte offset.

- [ ] **Step 4: Run Codex and full tests**

Run: `cargo test --lib providers::codex::tests && cargo test`
Expected: PASS.

- [ ] **Step 5: Commit Task 2**

```bash
git add src/providers/mod.rs src/providers/codex.rs
git commit -m "feat(codex): add conservative runtime states, pre-delete read check, and bounded preview"
```

---

### Task 3: `AgyProvider` Upgrade (Official List/Clean, Prefix Safety, Root Consistency, Orphan Lifecycle)

**Files:**
- Modify: `src/providers/agy.rs`

**Interfaces:**
- Consumes: `is_safe_session_id`, `strip_ansi_csi`, `for_each_bounded_line`, `read_bounded_preview_lines`, `run_noninteractive_command`, `probe_timeout`, `reprobe_timeout`, `REPROBE_TTL`, `SessionRuntimeState`, `ActionResult`, `PreviewMessage`.
- Produces:
  - `AgyProvider::with_test_cli_config(root: PathBuf, bin: Option<PathBuf>, timeout: Duration, cli_enabled: bool) -> Self` (keeps `with_config(root, bin)` defaulting `cli_enabled = false` for root-mismatch tests).
  - `AgyProvider::capabilities()` returning `can_delete_official: true, can_delete_local: true, can_resume: true, can_archive: false, can_purge_project: false`.
  - Three-state `agy conversations list --limit 0` parser (`EmptyValid`, `FullValid`, `IncompleteOrFailed`).
  - `AgyProvider::delete_sessions` with `REPROBE_TTL = 2s` adaptive fail-closed live re-check, exact ID + prefix-collision guard on both live list and disk, `agy conversations clean --yes -- <id>`, post-delete `.pb` absence verification, and cloned `Orphan` transition in `ActionResult.updated_session`.

- [ ] **Step 1: Write failing unit tests in `src/providers/agy.rs`**

Add/update tests covering:
- `test_agy_discovers_pb_and_brain_and_distinguishes_orphans`:
  - `.pb` + `brain/<id>` with healthy fake `agy conversations list` → `Idle`/`Running`, `has_official_delete = true`, `has_local_delete = false`, `can_resume = true`, combined size, `cwd` merged before `directory` filter, `updated = max(pb_mtime, transcript_updated)`.
  - `brain/<id>` without `.pb` → `Orphan`, `can_resume = false`, `has_official_delete = false`, `has_local_delete = true`.
  - `.pb` without `brain/` directory at all (missing `brain/` dir does NOT early-return empty!).
- `test_agy_list_parser_three_states_and_timestamp_in_title`:
  - `No saved conversations found.` → `EmptyValid`.
  - ANSI-colored valid output where `TITLE` contains `"fix 2026-12-14 09:00 bug"` → anchors on **first** `YYYY-MM-DD HH:MM`, parses `STATUS` and full `TITLE` cleanly → `FullValid`.
  - Output with valid header + 1 unparseable row → `IncompleteOrFailed` (`has_official_delete = false`, unmatched `.pb` stays non-orphan `Unknown`, never `Orphan`!).
- `test_agy_prefix_collision_blocks_official_delete_and_verifies_post_delete_disk`:
  - Existence of `<UUID>.backup.pb` alongside or without `<UUID>.pb` blocks official delete (and `has_official_delete = false` during discovery).
  - Fake `agy conversations clean --yes -- <id>` verifies exact `--` arg vector, fails if `.pb` still exists on disk after exit 0, and transitions to cloned `Orphan` (preserving `cwd`, `title`, `is_current_dir`) when `.pb` is gone and `brain/<id>` remains.
- `test_agy_custom_root_disables_cli_list_clean_and_resume`: custom `AGY_HOME` (`cli_enabled = false`) refuses `list`, `clean`, and `resume_command` (`can_resume = false`, `has_official_delete = false`).
- `test_agy_delete_sessions_reprobe_fail_closed_and_running_block`: live re-check timeout/error aborts batch fail-closed; live re-check returning `running` aborts that target; `Orphan` delete refuses if `.pb` reappeared on disk.
- `test_agy_session_preview_reads_brain_not_pb_and_is_bounded`: normal AGY session (`path = Some(pb_path)`) resolves `brain/<id>/.system_generated/logs/transcript.jsonl` and returns bounded preview.

- [ ] **Step 2: Run AGY tests to verify they fail**

Run: `cargo test --lib providers::agy::tests`
Expected: FAIL.

- [ ] **Step 3: Implement upgraded `AgyProvider` in `src/providers/agy.rs`**

Key implementation notes:
- `default_agy_root()` resolves `$HOME/.gemini/antigravity-cli`; `cli_root_consistent = canonical_directory(&self.root) == canonical_directory(&default_agy_root()) || self.cli_enabled_for_test`.
- Prefix collision check helper `has_prefix_collision(id: &str, all_stems: &HashSet<String>) -> bool`: returns `true` if any `other != id` has `other.starts_with(id)`.
- In `discover_sessions`, collect ALL non-symlink regular `*.pb` stems in `conversations/` into `disk_pb_all_stems` (for prefix collision) and valid session `.pb` files (stem contains no `.` and `is_safe_session_id(stem)`) into `disk_pb_sessions`.
- Update `DATA_DESCRIPTIONS` (`conversations` and `brain` both get `action = "会话"` in `describe_data_entry`) and `data_advice`.

- [ ] **Step 4: Run AGY tests and verify green**

Run: `cargo test --lib providers::agy::tests`
Expected: PASS.

- [ ] **Step 5: Commit Task 3**

```bash
git add src/providers/agy.rs
git commit -m "feat(agy): add official conversations list/clean, prefix-collision guard, and orphan lifecycle"
```

---

### Task 4: `ClaudeProvider` Upgrade (Root Consistency, Fail-Closed `agents --json`, `purge` Guard, Preview)

**Files:**
- Modify: `src/providers/claude.rs`

**Interfaces:**
- Consumes: `is_safe_session_id`, `for_each_bounded_line`, `read_bounded_preview_lines`, `run_noninteractive_command`, `probe_timeout`, `reprobe_timeout`, `REPROBE_TTL`, `SessionRuntimeState`, `ActionResult`, `PreviewMessage`.
- Produces:
  - `ClaudeProvider::from_env()` reading `CLAUDE_HOME` → `CLAUDE_CONFIG_DIR` → `~/.claude` and checking `cli_root_consistent` against `effective_claude_cli_root()` (`CLAUDE_CONFIG_DIR` → `~/.claude`).
  - `ClaudeProvider::with_test_cli_config(root: PathBuf, bin: Option<PathBuf>, timeout: Duration, cli_enabled: bool) -> Self` (keeps `with_config(root, bin, timeout)` with `cli_enabled = true` ONLY when `root` matches effective root or update existing `purge` unit tests to use `with_test_cli_config(..., true)` so root mismatch is genuinely enforced!).

- [ ] **Step 1: Write failing unit tests in `src/providers/claude.rs`**

Add/update tests covering:
- `test_claude_agents_fail_closed_denylist_and_three_states`:
  - `[]` → `EmptyValid` → local `.jsonl` sessions become `Idle`.
  - Active interactive session with NO `status` field or `status: "idle"` → `Running` (denylist!).
  - Terminal entry (`status: "completed"` or `running: false`) → NOT `Running`.
  - Array with 1 valid active entry + 1 active object missing `sessionId` → `IncompleteOrFailed` (extracted ID → `Running`, unmatched local sessions → `Unknown`, NEVER `Idle`!).
  - Invalid JSON or exit 1 → `IncompleteOrFailed` (all `Unknown` + `fallback_note`).
  - Zero `.jsonl` files in `projects/` → does NOT spawn `claude agents`.
- `test_claude_root_consistency_blocks_agents_purge_and_resume`:
  - Custom root (`cli_enabled = false`) skips `claude agents`, sets `can_resume = false`, refuses `resume_command`, and refuses BOTH `purge_project(..., true)` and `purge_project(..., false)`.
- `test_claude_delete_sessions_reprobe_and_unknown_policy`:
  - Live `claude agents --json` showing session now `Running` aborts deletion.
  - Probe failure on `Idle` session fails closed (aborts delete); probe failure on `Unknown` session (where user accepted TUI unknown-state warning) proceeds with local containment delete.
- `test_claude_purge_project_blocks_running_by_cwd_or_session_id_and_fails_closed`:
  - `--yes` aborted if live `claude agents --json` matches project `cwd` OR a `.jsonl` `sessionId` inside the project dir, OR if live probe fails/returns incomplete JSON.
- `test_claude_session_preview_bounded`: verifies bounded preview extracts non-`isMeta` user + assistant text blocks without OOM on oversized lines.

- [ ] **Step 2: Run Claude tests to verify they fail**

Run: `cargo test --lib providers::claude::tests`
Expected: FAIL.

- [ ] **Step 3: Implement upgraded `ClaudeProvider` in `src/providers/claude.rs`**

Key implementation notes:
- Migrate `parse_claude_jsonl` and `resolve_project_purge_target` to `for_each_bounded_line(path, 512 * 1024, ...)`.
- `probe_claude_agents(&self, timeout: Duration)` uses `run_noninteractive_command(bin, &["agents", "--json"], timeout)` (strictly parsing `output.stdout`, never `stderr`).
- Update existing `test_claude_purge_dry_run_and_yes_workflow` to use `with_test_cli_config(..., true)` (with fake `claude` script handling both `agents --json` returning `[]` and `purge`) so real root-consistency enforcement is preserved.

- [ ] **Step 4: Run Claude tests and verify green**

Run: `cargo test --lib providers::claude::tests`
Expected: PASS.

- [ ] **Step 5: Commit Task 4**

```bash
git add src/providers/claude.rs
git commit -m "feat(claude): add root consistency guard, fail-closed agents status probe, and bounded preview"
```

---

### Task 5: TUI Upgrade (Smart Sort, `STATUS`/`DEL` Table, Quick Filter, Strict Confirmations, Preview & Refresh)

**Files:**
- Modify: `src/tui.rs`

**Interfaces:**
- Consumes: `SessionTableLayout`, `session_table_layout`, `compact_session_size_summary`, `is_safe_session_id`, `SessionRuntimeState`, `DeleteMode`, `evaluate_delete_policy`, `annotate_current_dir`, `QuickFilter`, `SortKey`, `PreviewMessage`, `Provider::session_preview`, `Provider::delete_sessions`.
- Produces:
  - `pub enum RefreshTarget { All, Single(ProviderKind) }`
  - Updated `ResumeRequest { pub source: ProviderKind, pub session_id: String, pub command: Vec<String>, pub cwd: Option<PathBuf> }`
  - Updated `Overlay`:
    - `SessionDetail { session: Session, preview: Vec<PreviewMessage> }`
    - `ConfirmDeleteOfficial { targets: Vec<Session>, skipped_running: usize, skipped_needs_local: usize, skipped_unavailable: usize, size_summary: String }`
    - `ConfirmDeleteStrict { official_targets: Vec<Session>, local_targets: Vec<Session>, unknown_count: usize, hidden_count: usize, skipped_running: usize, skipped_needs_local: usize, skipped_unavailable: usize, size_summary: String }`
  - Updated `TuiApp::new(providers, sessions, allow_local_delete, directory_filter, launch_cwd, initial_query)` and `run_tui(providers, sessions, allow_local_delete, directory_filter, launch_cwd, initial_query)`.
  - `TuiApp::execute_refresh(&mut self, target: RefreshTarget)` (re-applies `directory_filter`, calls `annotate_current_dir`, prunes stale `marked` keys, clears `data_advice_cache`, re-anchors selection).

- [ ] **Step 1: Write failing unit tests in `src/tui.rs`**

Add/update tests covering:
- `test_tui_smart_sort_default_and_sort_keys_0_to_7`: verifies default `SortKey::Smart`, `0` resets to `Smart`, `1-7` map to `Status`, `Delete`, `Size`, `Updated`, `Title`, `Cwd`, `Source`.
- `test_tui_quick_filter_cycle_and_two_step_esc`: verifies `f` cycles `All → CurrentDir → Deletable → Running → All`; first `Esc` clears search query, second `Esc` resets `quick_filter` + `source_filter` + `session_selected = 0` + `session_offset = 0`.
- `test_tui_session_detail_d_deletes_only_viewed_session_and_r_resumes`: marks A & B, opens detail on unmarked C, presses `d` → confirm targets ONLY `[C]` (NOT A & B!); pressing `r` inside detail closes overlay and sets `pending_resume` with `C`'s `source` and `session_id`.
- `test_tui_confirm_delete_strict_for_unknown_local_and_hidden_marks`:
  - Official `Unknown` session (even with `delete_confirm_all = true`) opens `ConfirmDeleteStrict` with `unknown_count = 1, local_targets.is_empty()` and ignores `A`.
  - Claude `Unknown` local session opens `ConfirmDeleteStrict` with BOTH `local_targets.len() == 1` AND `unknown_count == 1`.
  - Marking sessions in Project A, searching Project B, and pressing `d` (even with `delete_confirm_all = true` on `Idle` Codex sessions!) opens `ConfirmDeleteStrict` with `hidden_count > 0` and ignores `A`.
- `test_tui_agy_delete_orphan_transition_and_archive_running_guard`:
  - `ActionResult.updated_session = Some(orphan)` replaces session in-place, removes from `marked`, preserves `is_current_dir`, and reports orphan transition in `status_message`.
  - `a` skips `Running` Codex sessions and updates `runtime_state` on archive/unarchive.
- `test_tui_ctrl_r_refresh_purity_and_directory_filter_retention`:
  - `Ctrl+R` in Sessions sets `pending_refresh = Some(RefreshTarget::All)` without triggering `r` resume or typing `'r'` in search; `execute_refresh` preserves `directory_filter`, updates `is_current_dir`, prunes stale `marked` keys, and re-anchors cursor.
- `test_tui_render_80x24_layout_and_detail_footer`: renders `TuiApp` onto a `ratatui::backend::TestBackend::new(80, 24)` in both Sessions view and `SessionDetail` overlay, verifying `CWD` column appears on 80-col, ASCII `@ ` marker appears on current-dir rows, and `SessionDetail` footer (`r 恢复`, `d 删除`, `Esc`) is visible without clipping.

- [ ] **Step 2: Run TUI tests to verify they fail**

Run: `cargo test --lib tui::tests`
Expected: FAIL.

- [ ] **Step 3: Implement TUI upgrades in `src/tui.rs`**

Key implementation notes:
- Compute `visible = self.visible_sessions()` ONCE in `render()` and pass `&visible` to `render_context_bar` and `render_sessions_table`.
- Guard `KeyCode::Char(_)` with `!key.modifiers.contains(KeyModifiers::CONTROL)` in `handle_sessions_key` and `handle_search_key`; handle `Ctrl+R` at top of `handle_key` (when `!search_active && overlay.is_none()`).
- In `execute_deletes`, group targets by `ProviderKind` (preserving order) and call `provider.delete_sessions(&group, self.allow_local_delete)`.
- In `run_tui`, process `pending_resume` (setting `pending_refresh = Some(RefreshTarget::Single(req.source))` after process exit) and `pending_refresh` (draw one frame with `"正在刷新..."` before calling `app.execute_refresh(target)`).
- In `trigger_data_action` (`action == "会话"`), reset `quick_filter = QuickFilter::All` and clear `session_query` if non-empty.
- In `build_resume_request`, check `session.can_resume` and `is_safe_session_id(&session.session_id)` before calling `provider.resume_command`.

- [ ] **Step 4: Run TUI tests and verify green**

Run: `cargo test --lib tui::tests`
Expected: PASS.

- [ ] **Step 5: Commit Task 5**

```bash
git add src/tui.rs
git commit -m "feat(tui): add STATUS/DEL columns, smart sort, quick filters, strict confirm, preview, and refresh"
```

---

### Task 6: CLI (`-q/--query`), Output (`--plain`/`--json`), `main.rs` Wiring, Integration Tests & Verification

**Files:**
- Modify: `src/cli.rs`
- Modify: `src/output.rs`
- Modify: `src/main.rs`
- Modify: `tests/cli_integration.rs`

**Interfaces:**
- Consumes: `annotate_current_dir`, `evaluate_delete_policy`, `filter_and_sort_sessions`, `QuickFilter`, `SortKey`, `run_tui` from Tasks 1–5.
- Produces:
  - `Cli::query: Option<String>` (`-q, --query <QUERY>`)
  - `write_tsv<W: Write>(out: &mut W, sessions: &[Session], allow_local_delete: bool) -> io::Result<()>`
  - `write_json<W: Write>(out: &mut W, sessions: &[Session], allow_local_delete: bool) -> io::Result<()>`

- [ ] **Step 1: Write failing tests in `src/cli.rs`, `src/output.rs`, and `tests/cli_integration.rs`**

Add/update tests covering:
- `src/cli.rs`: parses `-q "rust del:ok"` and `--query "src:agy"`.
- `src/output.rs`:
  - `write_tsv` header is `"SOURCE\tSTATE\tSTATUS\tUPDATED\tSESSION_ID\tSIZE\tNAME / INTRO\tCWD\tDELETABLE"`, column 3 outputs `runtime_state.as_str()`, column 9 outputs `delete_mode.as_str()` reflecting `allow_local_delete`.
  - `write_json` preserves all existing keys AND includes `runtime_state`, `can_resume`, `deletable`, `delete_mode`, `delete_reason`, `is_current_dir`.
- `tests/cli_integration.rs`:
  - End-to-end `--json` & `--plain` with AGY `.pb + brain` session, AGY `brain`-only `orphan` session, and Claude session: verifies new fields, 9th TSV column, `--allow-local-delete` changing `delete_mode`, `-q "src:claude"` and `-q "del:可删"` filtering, and smart sort pinning a session matching `Command::current_dir(...)` ahead of a newer session from another directory!

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test --lib cli::tests output::tests && cargo test --test cli_integration`
Expected: FAIL.

- [ ] **Step 3: Implement `src/cli.rs`, `src/output.rs`, and `src/main.rs`**

Key implementation notes:
- In `main.rs`:
  - Capture `let launch_cwd = std::env::current_dir().ok().map(|p| canonical_directory(&p));`
  - After parallel discovery, call `annotate_current_dir(&mut sessions, launch_cwd.as_deref());`
  - For `--json` / `--plain` / non-TTY: apply `filter_and_sort_sessions(&sessions, None, QuickFilter::All, cli.query.as_deref().unwrap_or(""), SortKey::Smart, true, cli.allow_local_delete)` and pass `cli.allow_local_delete` to `write_json`/`write_tsv`.
  - For interactive TUI: pass `cli.directory`, `launch_cwd`, `cli.query.unwrap_or_default()`, and `cli.allow_local_delete` into `run_tui`.

- [ ] **Step 4: Run full verification suite**

Run:
```bash
cargo test
cargo clippy --all-targets -- -D warnings
cargo build --release
```
Expected: ALL tests pass, zero clippy warnings, release binary builds cleanly.

- [ ] **Step 5: Commit Task 6**

```bash
git add src/cli.rs src/output.rs src/main.rs tests/cli_integration.rs
git commit -m "feat(cli): add -q query filter, smart non-interactive sort, and deletability output fields"
```
