# codu

[简体中文](README.md) | [English](README.en.md)

A Rust-based terminal browser for local **Codex**, **AGY** (Antigravity), and **Claude Code** sessions and data directories, with opt-in read-only support for **DeepSeek Harness (DSH)**. Inspired by `ncdu` and `top`, it lets you inspect, filter, sort, and clean sessions across multiple local AI coding tools and browse their data directories in one interface.

[Feature matrix, evidence and limitations (Chinese)](docs/capabilities.md) · [DeepSeek Harness integration notes (Chinese)](docs/dsh-feasibility.md)

> [!WARNING]
> This project is experimental. Deletion is permanent. Read the [Security model](#security-model) and [Known limitations](#known-limitations) before relying on it for routine cleanup.

This is an unofficial community project and is not affiliated with OpenAI, Google, Anthropic, or DeepSeek.

## Features

- **Single-binary Rust + `ratatui` TUI**: `ncdu`-style full-screen terminal UI with arrow-key and `j` / `k` navigation across macOS, Linux, and Windows
- **Smart sorting** puts sessions in the launch directory first, newest first within each group. With no matches, all sessions sort by update time.
- **Find and preview** sessions with `s` for source, `f` for filters and `/` for search. Press `Enter` to preview. In details, `r` and `d` act only on that session.
- **Multi-root Data view**: `Tab` switches between Sessions and Data; with multiple providers enabled, Data starts at a virtual provider-root list (`$CODEX_HOME`, `$AGY_HOME`, `$CLAUDE_HOME`), `Enter` drills in, `h`/`←` navigates back
- **Claude Code project-level `purge`**: inside Claude's `projects/` directory, press `d` on a project to run `claude purge --dry-run` preview first, then confirm `claude purge --yes` and prune matching in-memory sessions automatically
- **Deletion policy** appears next to runtime state in `STATUS` and `DEL`. Codex and AGY main records use official commands. Claude transcripts and orphan AGY directories require explicit local opt-in.
- **Resume & scriptable export**: press `r` to resume supported sessions; supports `--plain` (TSV) and `--json` non-interactive output

## Find DeepSeek Harness conversations

DSH is an opt-in, read-only source in v0.5.0. The default command still loads Codex, AGY and Claude Code. Add each desired source explicitly to mix them.

```console
codu --source dsh
codu --source dsh -q "cwd:."
codu --source codex --source agy --source claude --source dsh
codu --source dsh --json
```

1. Search by title, ID or folder with `/`. Press `Enter` to check the first available user prompt. A star marks log modification time. Creation time is the fallback. Missing titles show the last eight ID characters.
2. Press `c` on a DSH row or in details to copy the full ID on local macOS. Other platforms, remote terminals and clipboard failures show the full ID for manual copying. Paste it into DSH sidebar search. Check workspace and archive filters if needed.
3. `r` shows guidance only. DSH never launches, sends a task, archives or deletes through codu. `--allow-local-delete` does not override this. Mixed batches skip DSH, and the DSH cursor blocks delete and archive even with other rows marked.

Only local v4 `session.v4.jsonl[.zstd]` logs are supported. Listings use headers and compatible cached titles. Opening previews are bounded and may be unavailable for inherited, large or damaged logs. Runtime state is unknown. No DSH installation is required to browse existing files. Building from source requires a C compiler for the bundled Zstandard library.

## Requirements

| Component | Requirement |
| --- | --- |
| Rust toolchain (building from source) | Rust 1.88+ (2024 edition) and `cargo` |
| Local AI tools (any subset) | `codex`, `agy`, and/or `claude` |
| Interactive terminal | ANSI/UTF-8 terminal on macOS, Linux, or Windows Terminal |

`--plain` and `--json` do not require a full-screen terminal. Missing tool directories or binaries are skipped gracefully without blocking other providers.

## Installation & Build

### Build from source (Rust)

```console
cargo build --release
./target/release/codu --version
```

Or install directly into Cargo's bin directory:

```console
cargo install --path .
codu --version
```

### Homebrew (macOS)

```console
brew tap ActivationEnergy/tap
brew install codu
```

## Quick start

```console
# Browse default providers (codex, agy, claude)
codu

# Filter to specific providers (repeatable)
codu --source codex --source claude

# Browse sessions whose working directory matches exactly
codu /path/to/project

# Combine query terms. cwd:. means the current directory
codu --json -q "src:agy status:idle cwd:."

# Allow local cleanup of Claude transcripts and AGY orphan directories
codu --allow-local-delete

# Tab-separated or JSON output
codu --plain
codu --source agy --json
```

`DIRECTORY` can be absolute, relative, or start with `~`; it is normalized and matched exactly against recorded working directories. When stdin or stdout is not a TTY (e.g. piped), `codu` automatically uses `--plain` output.

## Command-line interface

```text
Usage: codu [OPTIONS] [DIRECTORY]
```

| Argument | Description |
| --- | --- |
| `DIRECTORY` | Optional. Only list sessions with an exact matching working directory |
| `--source <SOURCE>` | Repeat for codex, agy, claude or dsh. DSH is opt-in. |
| `-q`, `--query` | Match all space-separated terms. Supports `src:`, `status:`, `state:`, `cwd:` and `del:` |
| `--allow-local-delete` | Allow local deletion of Claude transcripts and AGY orphan directories |
| `--plain` | Print tab-separated rows instead of opening the full-screen UI |
| `--json` | Print complete JSON (including `source`, `size_bytes`, and `path`) |
| `--verbose` | Print provider fallback notes and warnings to stderr |
| `-V`, `--version` | Show the codu version |
| `-h`, `--help` | Show help |

## Interactive keys

### Navigation & filtering

| Key | Action |
| --- | --- |
| `↑` / `↓`, `j` / `k` | Move up/down |
| `PgUp` / `PgDn`, `g` / `G` | Page up/down, jump to first/last row |
| `Tab` | Switch between Sessions and Data (preserving sort, search, and position per view) |
| `s` | Cycle source filter in Sessions view (all → each enabled provider → all) |
| `f` | Cycle through all, current directory, deletable and running |
| `Ctrl+R` | Refresh sessions or the current data directory. Returning from resume refreshes that provider automatically. |
| `/` | Search the current view, then press `Enter` |
| `Esc` | Close details; cancel search input or clear active search filter |
| `Space` | Mark or unmark a session for batch `a` / `d` actions |
| `Enter` / `l` / `→` | Open session details, or enter directory / view file info in Data view |
| `h` / `←` / `Backspace` | Go to parent directory in Data view (returns to virtual provider-root list from a provider root) |
| `i` / `R` | Inspect item details / view provider cleanup advice in Data view |
| `?` / `q` | Open help / go back or quit |

### Sorting

| Key | Sessions sort column | Data sort column |
| --- | --- | --- |
| `0` | Smart | — |
| `1` | `STATUS` | `NAME` |
| `2` | `DEL` | `SIZE` |
| `3` | `SIZE` | `UPDATED` |
| `4` | `UPDATED` | `ACTION` / `STATUS` |
| `5` | `NAME / INTRO` | — |
| `6` | `CWD` | — |
| `7` | `SRC` | — |
| `<` / `>` (`,` / `.`) | Previous / next sort column | Previous / next sort column |
| `o` | Toggle ascending `↑` / descending `↓` | Toggle ascending `↑` / descending `↓` |

### Session & Data actions

| Key | View | Action |
| --- | --- | --- |
| `a` | Sessions | Archive / unarchive (applies only to Codex sessions; unsupported providers are skipped and reported) |
| `d` | Sessions | Delete selected or marked sessions (routed by provider capability) |
| `r` | Sessions | Suspend TUI and resume the current session (omits `cwd` when the recorded directory no longer exists)  · DSH shows instructions only |
| `d` | Data | On `action=会话`, jump to Sessions filtered to that provider sorted by size desc; on Claude `projects/<proj>`, run `purge` preview & cleanup |

### Delete confirmation

- `A` applies only to visible official targets with known status. Running sessions are protected. If an idle state becomes unknown, deletion stops. Refresh before retrying.
- Local targets, unknown states and marks hidden by filters always require explicit `y` or `Y`.
- Project cleanup checks the Claude preview against the selected directory. Confirmation repeats the preview and checks active sessions. Unverified targets or incomplete session probes stop cleanup.

## Data sources & environment variables

- **Codex**: connects to the shared app-server Unix WebSocket (`$CODEX_HOME/app-server-control/app-server-control.sock`) first, falls back to a temporary `codex app-server` over JSONL stdio, and finally falls back to scanning `sessions/` and `archived_sessions/`.
- **AGY** merges `conversations/*.pb` with `brain/<id>`. Official cleanup can leave an orphan directory. Non-default roots disable official actions.
- **Claude Code**: scans `$CLAUDE_HOME/projects/<encoded-proj>/*.jsonl` (default `~/.claude/projects`) for summaries, working directories, and initial user prompts.

| Environment variable | Purpose |
| --- | --- |
| `CODEX_HOME` / `CODEX_BIN` | Override Codex data directory (default `~/.codex`) or `codex` executable |
| `AGY_HOME` / `AGY_BIN` | Override AGY data directory (default `~/.gemini/antigravity-cli`) or `agy` executable |
| `CLAUDE_HOME` / `CLAUDE_BIN` | Root priority is `CLAUDE_HOME`, `CLAUDE_CONFIG_DIR`, then `~/.claude`. Official actions require a match with the CLI configuration root. |
| `DSH_HOME` | DSH home, default `~/.dsh`. Data view is limited to `sessions/`. |
| `CODU_TIMEOUT` | Timeout in seconds for non-interactive provider operations; default `30` |

## Output fields

| Field | Meaning |
| --- | --- |
| `source` / `SOURCE` | `codex`, `agy`, `claude`, `dsh` |
| `state` / `STATE` | Session state (`active`, `archived`, `local`) |
| `status` | Provider status in JSON |
| `runtime_state` / `STATUS` | TSV column 3 now reports running, idle, archived, orphan or unknown |
| `delete_mode` / `DELETABLE` | New TSV column 9 reports official, local, blocked_running, needs_local_flag or unavailable |
| `deletable`, `delete_reason`, `can_resume`, `is_current_dir` | JSON policy, reason, resume capability and launch directory match |
| `updated` / `UPDATED` | Latest update timestamp (local timezone) |
| `session_id` / `SESSION_ID` | Session / thread ID |
| `size_bytes` / `SIZE` | Session disk size; JSON `null` and table `?` when unknown |
| `size_error` | Reason the size is unknown (JSON only) |
| `title` / `NAME / INTRO` | Title or first recognizable user request |
| `cwd` / `CWD` | Recorded working directory |
| `path` | Local session file or directory path (JSON only) |

## Security model

- Browsing, filtering, and exporting are read-only by default.
- Codex deletion uses shared app-server `thread/delete` or falls back to `codex delete --force <UUID>` without retrying across paths on rejection/timeout.
- Local deletion for AGY and Claude Code is refused unless `--allow-local-delete` is passed, and strictly verifies parent-directory containment while refusing symlinks.
- Config files, credentials, SQLite databases, and unverified caches remain read-only in Data view; only Claude `projects/<proj>` supports official `claude purge`.
- External CLIs are invoked via argument arrays without shell interpolation.

## Known limitations

- AGY and Claude batch checks reuse results for up to two seconds. External tools cannot atomically check and delete. Avoid resuming a session concurrently with deletion.
- Session sizes are estimates. Capabilities describe policy and still require an available tool at execution time.
- Opt-in local deletion for AGY / Claude single sessions removes local files/directories only and may leave external index references behind.
- SQLite free-page estimates read only the main database header and exclude pending WAL updates.

## Development & verification

```console
cargo test
cargo clippy --all-targets -- -D warnings
cargo build --release
```

## License

This project is licensed under the [MIT License](LICENSE).
