# `codu` Rust Multi-Provider Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Rewrite `codu` in Rust as a fast, single-binary multi-provider TUI & CLI managing local Codex, AGY (`agy`), and Claude Code (`claude`) sessions and data directories with strict capability-based safety.

**Architecture:** Synchronous Rust + lightweight `std::thread` model (Approach R1): `clap` CLI, `ratatui` + `crossterm` TUI, `tungstenite` over local Unix sockets for Codex `app-server`, pure-Rust 100-byte SQLite header freelist reader, and a `Provider` trait implemented by `CodexProvider`, `AgyProvider`, and `ClaudeProvider`. Discovery runs in parallel across enabled providers with a stderr progress indicator; destructive actions default strictly to official contracts, with opt-in `--allow-local-delete` guarded by canonical containment checks and per-item confirmation.

**Tech Stack:** Rust (edition 2024, `rustc 1.100+`), `clap 4`, `ratatui 0.29`, `crossterm 0.28`, `serde 1`, `serde_json 1`, `tungstenite 0.26` (no TLS), `chrono 0.4`, `unicode-width 0.2`, `tempfile 3` (dev).

**Spec:** [docs/superpowers/specs/2026-12-06-multi-provider-design.md](file:///Users/xiaojf/projects/ActivationEnergy/codu/.worktrees/multi-provider/docs/superpowers/specs/2026-12-06-multi-provider-design.md)

## Global Constraints

- Single Cargo binary `codu` on branch `feat/multi-provider` in worktree `.worktrees/multi-provider`; no `tokio` or async runtime; no C/SQLite native dependency.
- Default mode executes ONLY official contracts (`codex` app-server/CLI delete/archive/resume, `claude` resume & project `purge`, `agy` resume); local file/dir deletion requires `--allow-local-delete`.
- External commands MUST use `std::process::Command` argument arrays (never shell string interpolation).
- Missing provider binaries or data directories MUST gracefully return 0 sessions without failing startup.
- Git commits use Author/Committer `ActivationEnergy <244162811+ActivationEnergy@users.noreply.github.com>`.

## Review Focus

1. **Malformed JSONL / invalid UTF-8 in transcripts** (`codex`, `agy`, `claude`): must skip bad lines lossily and never panic or abort scanning other sessions (pinned in Tasks 3, 4, 5).
2. **Symlinks & path traversal under `--allow-local-delete`**: `data_size` must never follow symlinks, and local deletion must refuse symlinks or canonical paths outside `brain/` or `projects/<proj>/` (pinned in Tasks 1, 4, 5).
3. **Missing provider root directories or CLI binaries**: discovery returns empty list cleanly and `resume`/actions return a clear user-facing error instead of panicking (pinned in Tasks 3, 4, 5).
4. **`A` (yes-to-all) leakage into local delete**: a prior `A` on pure-Codex deletion must NEVER bypass confirmation when a subsequent delete includes `agy` or `claude` local-delete targets (pinned in Task 6).
5. **Failed `claude purge --dry-run` & vanished `session.cwd` on `resume`**: failed dry-run must abort before `--yes`; vanished `cwd` must fall back to `None` (inherit current dir) rather than failing `Command::spawn` (pinned in Tasks 5, 6).

---

### Task 1: Cargo Project Scaffold, Core Models & Filesystem/Text Utilities

**Files:**
- Delete: `codu.py`, `test_codu.py`, `pyproject.toml`, `MANIFEST.in`, `codu`
- Create: `Cargo.toml`, `src/lib.rs`, `src/main.rs`, `src/models.rs`, `src/fs_util.rs`

**Interfaces:**
- Produces (`src/models.rs`):
  - `ProviderKind` (`Codex`, `Agy`, `Claude`) with `as_str(&self) -> &'static str`, `label(&self) -> &'static str`
  - `ProviderCapabilities { can_archive, can_delete_official, can_delete_local, can_resume, can_purge_project }`
  - `Session { source, updated, state, status, session_id, size_bytes, size_error, title, cwd, path }` + `Session::key(&self) -> (ProviderKind, String)`
  - `DataEntry { source, path, kind, size_bytes, updated, description, impact, basis, action, complete, purge_target }`
  - `DiscoveryResult { sessions: Vec<Session>, fallback_note: Option<String> }`
  - `ActionResult { ok: bool, detail: String }`
  - `SortKey` (`State`, `Size`, `Updated`, `Title`, `Cwd`, `Source`), `DataSortKey` (`Name`, `Size`, `Updated`, `Action`)
  - `filter_and_sort_sessions(sessions: &[Session], source_filter: Option<ProviderKind>, query: &str, sort_key: SortKey, descending: bool) -> Vec<Session>`
  - `filter_and_sort_data(entries: &[DataEntry], query: &str, sort_key: DataSortKey, descending: bool) -> Vec<DataEntry>`
- Produces (`src/fs_util.rs`):
  - `allocated_bytes(meta: &std::fs::Metadata) -> u64`
  - `data_size(path: &Path, seen: &mut HashSet<(u64, u64)>) -> (u64, bool)`
  - `sqlite_free_bytes(path: &Path) -> Option<u64>`
  - `canonical_directory(path: &Path) -> PathBuf`
  - `shorten_home(path: &str) -> String`
  - `human_size(size: Option<u64>) -> String`
  - `session_size_summary(sessions: &[Session]) -> String`
  - `normalize_text(value: &str) -> String`
  - `parse_timestamp(value: &str) -> Option<DateTime<Utc>>`
  - `operation_timeout() -> Duration`
  - `display_width(value: &str) -> usize`, `fit_text(value: &str, width: usize) -> String`, `fit_text_end(value: &str, width: usize) -> String`
  - `session_column_widths(terminal_width: usize) -> (usize, usize)`

- [ ] **Step 1: Remove legacy Python files and scaffold `Cargo.toml` + `src/lib.rs` + `src/main.rs`**
  - Create `Cargo.toml` with package `name = "codu"`, `version = "0.4.0"`, `edition = "2024"`, and the exact dependencies from Spec Section 4 (`clap`, `ratatui`, `crossterm`, `serde`, `serde_json`, `tungstenite` with `default-features = false`, `chrono`, `unicode-width`, dev-dep `tempfile`).
  - Export `pub mod fs_util; pub mod models;` in `src/lib.rs`; stub `fn main() {}` in `src/main.rs`.

- [ ] **Step 2: Write unit tests in `src/models.rs` and `src/fs_util.rs`**
  - `test_data_size_dedups_hardlinks_and_ignores_symlinks`: create a file + hardlink + symlink to outside dir, verify hardlink counted once and symlink target not traversed.
  - `test_sqlite_free_bytes_reads_header_and_skips_symlinks`: craft a valid 100-byte SQLite header with `page_size=4096, freelist_count=5` -> `Some(20480)`, `page_size=1, freelist_count=2` -> `Some(131072)`, bad magic -> `None`, symlink -> `None`.
  - `test_wide_char_fit_text_and_fit_text_end`: assert CJK truncation with `…` and path suffix retention.
  - `test_filter_and_sort_sessions_unknown_size_last`: assert `size_bytes: None` sorts last in both ascending and descending `SortKey::Size`, and `source_filter` filters accurately.

- [ ] **Step 3: Implement `src/models.rs` and `src/fs_util.rs`**
  - Implement all structs, enums, sorting/filtering, filesystem helpers, pure-Rust SQLite header parser, and `unicode-width` text fitting.

- [ ] **Step 4: Run `cargo test` to verify all Task 1 tests pass**
  - Run: `cargo test`
  - Expected: PASS (0 failures, 0 warnings).

- [ ] **Step 5: Commit**
  - `git add -A && git commit -m "feat: scaffold Rust project with core models and fs utilities"`

---

### Task 2: Provider Trait, CLI Parsing & Non-Interactive Output

**Files:**
- Create: `src/providers/mod.rs`, `src/cli.rs`, `src/output.rs`
- Modify: `src/lib.rs`

**Interfaces:**
- Consumes: `models::*`, `fs_util::*`
- Produces (`src/providers/mod.rs`):
  - `pub trait Provider: Send + Sync` (all methods from Spec Section 5.3)
  - `pub fn deduplicate_sources(sources: &[ProviderKind]) -> Vec<ProviderKind>` (empty -> `[Codex, Agy, Claude]`, preserves order, deduplicates)
- Produces (`src/cli.rs`):
  - `#[derive(Parser)] pub struct Cli { pub directory: Option<PathBuf>, pub json: bool, pub plain: bool, pub source: Vec<ProviderKind>, pub allow_local_delete: bool, pub verbose: bool }`
- Produces (`src/output.rs`):
  - `pub fn write_tsv<W: Write>(out: &mut W, sessions: &[Session]) -> io::Result<()>`
  - `pub fn write_json<W: Write>(out: &mut W, sessions: &[Session]) -> io::Result<()>`
  - `pub struct StartupProgress` with `new(enabled: bool)`, `update(&self, msg: impl Into<String>)`, and `Drop` clearing the stderr line.

- [ ] **Step 1: Write unit tests in `src/cli.rs`, `src/output.rs`, and `src/providers/mod.rs`**
  - `test_cli_parses_repeatable_source_and_allow_local_delete`: verify `--source agy --source codex --allow-local-delete /tmp` and mutual exclusion of `--json` / `--plain`.
  - `test_write_tsv_includes_source_and_unknown_size`: verify header starts with `SOURCE\tSTATE\tSTATUS\tUPDATED\tSESSION_ID\tSIZE\tNAME / INTRO\tCWD`, `None` size prints `?`, `Some(0)` prints `0B`.
  - `test_write_json_includes_source_and_preserves_legacy_keys`: parse JSON output and verify `source`, `size_bytes`, `size_error`, `path`, `updated`, `session_id`, `state`, `status`, `title`, `cwd`.
  - `test_startup_progress_disabled_is_noop`: verify `StartupProgress::new(false)` updates and drops cleanly without stderr noise.

- [ ] **Step 2: Implement `src/providers/mod.rs`, `src/cli.rs`, and `src/output.rs`**
  - Wire modules into `src/lib.rs`.

- [ ] **Step 3: Run `cargo test` to verify Task 2 passes**
  - Run: `cargo test`
  - Expected: PASS.

- [ ] **Step 4: Commit**
  - `git add src/ && git commit -m "feat: add Provider trait, CLI parser, and TSV/JSON output"`

---

### Task 3: `CodexProvider` — App-Server Transport, JSONL Fallback & Data View

**Files:**
- Create: `src/providers/codex.rs`
- Modify: `src/providers/mod.rs`

**Interfaces:**
- Consumes: `models::*`, `fs_util::*`, `providers::Provider`
- Produces (`src/providers/codex.rs`):
  - `pub struct CodexProvider { root: PathBuf, bin: Option<PathBuf>, timeout: Duration }`
  - `CodexProvider::from_env() -> Self`, `CodexProvider::with_config(root: PathBuf, bin: Option<PathBuf>, timeout: Duration) -> Self`
  - `impl Provider for CodexProvider`

- [ ] **Step 1: Write unit & integration tests in `src/providers/codex.rs`**
  - `test_codex_jsonl_fallback_discovers_renames_and_skips_injected_and_bad_lines`: verify `session_index.jsonl` title override, `INJECTED_USER_PREFIXES` & `"Side conversation boundary."` skipping, malformed JSONL line tolerance, exact `directory` filtering, and missing root returning empty list.
  - `test_codex_stdio_app_server_paginates_and_drains_large_stderr`: spawn a tiny shell/python fake `codex` script writing >100KB to stderr and returning 2 pages of `thread/list`, assert all sessions parsed with runtime status and no deadlock.
  - `test_codex_shared_websocket_lists_and_deletes_without_retry` (`#[cfg(unix)]`): spin up an in-process `UnixListener` + `tungstenite::accept` server serving `initialize`, `thread/list`, and `thread/delete`; verify shared socket listing, shared socket delete, and that a server-rejected `thread/delete` does NOT fall back to CLI `codex delete`.
  - `test_codex_data_view_classifies_entries_and_sqlite_advice`: verify `sessions/` (`"会话"`), `cache/codex_app_directory` (`"核查"`), `thread_history_1.sqlite` (`"只读"`), and `data_advice` reports SQLite freelist bytes.

- [ ] **Step 2: Implement `AppServerClient` and `CodexProvider` in `src/providers/codex.rs`**
  - Unix socket WebSocket client (`#[cfg(unix)]`) using `tungstenite::client("ws://localhost/", stream)` with shared handshake deadline `min(2s, timeout)`.
  - Stdio child process client with background stdout reader (`mpsc::Receiver`) and stderr drainer (`VecDeque<String>` capped at 100 lines), deadline-enforced request loop, and graceful-then-kill shutdown.
  - 3-tier discovery (shared socket -> temp stdio `codex app-server` -> local JSONL fallback) returning `fallback_note` when falling back.
  - Delete: connect shared socket -> `thread/delete`; fall back to `codex delete --force <id>` ONLY if connect/handshake failed before sending `thread/delete`.
  - Archive/unarchive via `codex archive` / `codex unarchive`; resume via `[bin, "resume", session_id]`.
  - Full `$CODEX_HOME` data descriptions (`DATA_DESCRIPTIONS`, `KNOWN_CACHE`) and `data_advice`.

- [ ] **Step 3: Run `cargo test codex` to verify all Codex tests pass**
  - Run: `cargo test codex`
  - Expected: PASS.

- [ ] **Step 4: Commit**
  - `git add src/providers/ && git commit -m "feat: implement CodexProvider with app-server and JSONL fallback"`

---

### Task 4: `AgyProvider` — `brain/<uuid>` Discovery, Transcript Parsing, Resume & Opt-In Delete

**Files:**
- Create: `src/providers/agy.rs`
- Modify: `src/providers/mod.rs`

**Interfaces:**
- Consumes: `models::*`, `fs_util::*`, `providers::Provider`
- Produces (`src/providers/agy.rs`):
  - `pub struct AgyProvider { root: PathBuf, bin: Option<PathBuf> }`
  - `AgyProvider::from_env() -> Self`, `AgyProvider::with_config(root: PathBuf, bin: Option<PathBuf>) -> Self`
  - `impl Provider for AgyProvider`

- [ ] **Step 1: Write unit tests in `src/providers/agy.rs`**
  - `test_agy_discovers_transcript_strips_user_request_and_falls_back_to_full`: verify `.system_generated/logs/transcript.jsonl` parsing (`USER_EXPLICIT` + `USER_INPUT`, stripping `<USER_REQUEST>...</USER_REQUEST>`), fallback to `.system_generated/logs/transcript_full.jsonl`, malformed JSONL line tolerance, skipping hidden dirs & symlinks, and missing `$AGY_HOME` returning empty list.
  - `test_agy_resume_command_and_archive_unsupported`: assert `[agy, "--conversation", id]` and `toggle_archive` returns `ok: false`.
  - `test_agy_delete_default_readonly_and_opt_in_containment`: assert default `allow_local_delete=false` refuses without deleting; `allow_local_delete=true` deletes valid `brain/<uuid>` dir; refuses symlinked dir and path outside `brain/`.
  - `test_agy_data_view_classifies_brain_as_sessions`: assert `brain/` has `action == "会话"`, `settings.json` / `mcp/` / `skills/` are `"只读"`.

- [ ] **Step 2: Implement `AgyProvider` in `src/providers/agy.rs`**
  - Scan `<root>/brain/` direct non-symlink, non-hidden directories; compute `data_size`; parse `transcript.jsonl` (fallback `transcript_full.jsonl`) line-by-line with lossy UTF-8 reading; extract title, latest `created_at` (fallback `mtime`), and heuristic `cwd` (valid existing directory path if found, else `""`).
  - Implement strict canonical containment check before `fs::remove_dir_all`.
  - Implement `$AGY_HOME` data descriptions & advice.

- [ ] **Step 3: Run `cargo test agy` to verify all AGY tests pass**
  - Run: `cargo test agy`
  - Expected: PASS.

- [ ] **Step 4: Commit**
  - `git add src/providers/ && git commit -m "feat: implement AgyProvider with transcript parsing and safe opt-in delete"`

---

### Task 5: `ClaudeProvider` — `projects/*/*.jsonl` Discovery, Resume, Opt-In Delete & Official `purge`

**Files:**
- Create: `src/providers/claude.rs`
- Modify: `src/providers/mod.rs`

**Interfaces:**
- Consumes: `models::*`, `fs_util::*`, `providers::Provider`
- Produces (`src/providers/claude.rs`):
  - `pub struct ClaudeProvider { root: PathBuf, bin: Option<PathBuf>, timeout: Duration }`
  - `ClaudeProvider::from_env() -> Self`, `ClaudeProvider::with_config(root: PathBuf, bin: Option<PathBuf>, timeout: Duration) -> Self`
  - `impl Provider for ClaudeProvider`

- [ ] **Step 1: Write unit tests in `src/providers/claude.rs`**
  - `test_claude_discovers_projects_summary_and_block_content`: verify `projects/*/*.jsonl` scanning, `summary` taking priority over `user`, both string and `[{"type":"text","text":...}]` user content, `isMeta: true` skipping, malformed line tolerance, `session_id` dedup keeping latest `updated`, and `directory` exact filtering.
  - `test_claude_delete_default_readonly_and_opt_in_containment`: assert default `allow_local_delete=false` refuses; `allow_local_delete=true` deletes valid `projects/<proj>/<id>.jsonl`; refuses symlink `.jsonl` and files outside `projects/<proj>/`.
  - `test_claude_data_view_purge_target_and_dry_run_command`: verify project subdirs resolve `purge_target` from `.jsonl` `cwd` with `action == "清理"` (and fall back to `"只读"` when no `cwd`), and test `purge_project(target, true/false)` against a fake `claude` script (including failed dry-run error propagation).

- [ ] **Step 2: Implement `ClaudeProvider` in `src/providers/claude.rs`**
  - Implement JSONL scanner, resume `[claude_bin, "--resume", session_id]`, containment-checked opt-in file delete, `$CLAUDE_HOME` data view & advice, and `purge_project` (`claude purge --dry-run <path>` / `claude purge --yes <path>` with timeout).

- [ ] **Step 3: Run `cargo test claude` to verify all Claude tests pass**
  - Run: `cargo test claude`
  - Expected: PASS.

- [ ] **Step 4: Commit**
  - `git add src/providers/ && git commit -m "feat: implement ClaudeProvider with project purge and safe opt-in delete"`

---

### Task 6: Interactive TUI (`ratatui`), Parallel Main Entry & Documentation

**Files:**
- Create: `src/tui.rs`
- Modify: `src/main.rs`, `src/lib.rs`, `src/providers/mod.rs`, `README.md`, `README.en.md`

**Interfaces:**
- Consumes: `cli::Cli`, `models::*`, `fs_util::*`, `output::*`, `providers::{Provider, CodexProvider, AgyProvider, ClaudeProvider, deduplicate_sources}`
- Produces (`src/tui.rs`):
  - `pub struct TuiApp` (pure testable state machine taking `Vec<Box<dyn Provider>>`, `Vec<Session>`, `allow_local_delete: bool`)
  - `pub fn run_tui(providers: Vec<Box<dyn Provider>>, sessions: Vec<Session>, allow_local_delete: bool) -> io::Result<()>`

- [ ] **Step 1: Write TUI state-machine & CLI integration tests in `src/tui.rs`**
  - `test_tui_source_filter_cycles_and_sort_keys_1_to_6`: verify `s` cycles `None -> Codex -> Agy -> Claude -> None`, keys `1`–`6` map to `State, Size, Updated, Title, Cwd, Source`, `/` search + `Esc` clear.
  - `test_tui_mixed_delete_without_local_delete_only_deletes_codex`: mark 1 codex + 1 agy session with `allow_local_delete=false`, press `d` -> confirms only codex, skips agy, reports skipped count.
  - `test_tui_local_delete_ignores_prior_yes_to_all`: confirm pure-codex delete with `A` (setting `delete_confirm_all=true`), then press `d` on an `agy` session with `allow_local_delete=true` -> MUST enter local-delete confirmation modal and ignore `A` key until explicit `y` is pressed.
  - `test_tui_multi_root_data_view_and_claude_purge_prunes_sessions`: `Tab` opens virtual provider-root list, `Enter` enters Claude root -> `projects/` -> project dir -> `d` runs dry-run preview -> `y` runs purge -> refreshes data view AND removes matching Claude sessions from `app.sessions` and `app.marked`.
  - `test_tui_resume_handles_missing_cwd_gracefully`: verify resume builds command with `cwd: None` when `session.cwd` does not exist on disk.

- [ ] **Step 2: Implement `src/tui.rs` and wire `src/main.rs`**
  - `TuiApp` state machine + `ratatui` rendering (top nav bar with `[允许本地删除]` badge when enabled, context bar with per-provider counts, session table with `SRC` column, detail/help/advice/confirm overlays, multi-root data view, `crossterm` alternate screen suspend/resume for `r`).
  - `src/main.rs`: parse `Cli`, build selected providers, run parallel discovery with `std::thread::scope` + `StartupProgress`, sort merged sessions by `updated` desc, print `--verbose` fallback notes to stderr, dispatch `--json` / `--plain` (or non-TTY) / `run_tui`.

- [ ] **Step 3: Update `README.md` and `README.en.md`**
  - Document Rust build/install (`cargo build --release`, `cargo test`), multi-provider support (`codex`, `agy`, `claude`), `--source`, `--allow-local-delete`, `s` shortcut, `1–6` sort keys, multi-root data view, and Claude project `purge`.

- [ ] **Step 4: Run full verification**
  - Run: `cargo test`
  - Run: `cargo clippy --all-targets -- -D warnings`
  - Run: `cargo run -- --help` and `cargo run -- --version`
  - Expected: All tests PASS, 0 clippy warnings, clean CLI help & version output.

- [ ] **Step 5: Commit**
  - `git add -A && git commit -m "feat: add ratatui multi-provider TUI, parallel CLI entry, and docs"`
