# codu

[简体中文](README.md) | [English](README.en.md)

A Rust-based terminal browser for local **Codex**, **AGY** (Antigravity), and **Claude Code** sessions and data directories. Inspired by `ncdu` and `top`, it lets you inspect, filter, sort, and clean sessions across multiple local AI coding tools and browse their data directories in one interface.

> [!WARNING]
> This project is experimental. Deletion is permanent. Read the [Security model](#security-model) and [Known limitations](#known-limitations) before relying on it for routine cleanup.

This is an unofficial community project and is not affiliated with OpenAI, Google, or Anthropic.

## Features

- **Single-binary Rust + `ratatui` TUI**: `ncdu`-style full-screen terminal UI with arrow-key and `j` / `k` navigation across macOS, Linux, and Windows
- **Parallel multi-provider discovery**: scans Codex, AGY, and Claude Code concurrently at startup and merges sessions sorted by latest update time
- **Source filtering & sorting**: dedicated `SRC` column, `s` cycles source filter (all / Codex / AGY / Claude), `1`–`6` sort by state, size, update time, title, working directory, or source
- **Multi-root Data view**: `Tab` switches between Sessions and Data; with multiple providers enabled, Data starts at a virtual provider-root list (`$CODEX_HOME`, `$AGY_HOME`, `$CLAUDE_HOME`), `Enter` drills in, `h`/`←` navigates back
- **Claude Code project-level `purge`**: inside Claude's `projects/` directory, press `d` on a project to run `claude purge --dry-run` preview first, then confirm `claude purge --yes` and prune matching in-memory sessions automatically
- **Layered safety model**: Codex uses official delete APIs; AGY and Claude Code single-session local deletion is disabled by default and requires `--allow-local-delete` (clearly badged as `[允许本地删除]` in the top bar)
- **Resume & scriptable export**: press `r` to resume the selected session directly; supports `--plain` (TSV) and `--json` non-interactive output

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
# Browse sessions across all providers (codex, agy, claude)
codu

# Filter to specific providers (repeatable)
codu --source codex --source claude

# Browse sessions whose working directory matches exactly
codu /path/to/project

# Opt in to restricted local deletion for providers without an official single-session delete CLI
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
| `--source <SOURCE>` | Filter providers (`codex` \| `agy` \| `claude`, repeatable; defaults to all) |
| `--allow-local-delete` | Allow restricted local file/directory deletion for providers without an official delete command |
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
| `/` | Search the current view; press `Enter` to confirm |
| `Esc` | Close details; cancel search input or clear active search filter |
| `Space` | Mark or unmark a session for batch `a` / `d` actions |
| `Enter` / `l` / `→` | Open session details, or enter directory / view file info in Data view |
| `h` / `←` / `Backspace` | Go to parent directory in Data view (returns to virtual provider-root list from a provider root) |
| `i` / `R` | Inspect item details / view provider cleanup advice in Data view |
| `?` / `q` | Open help / go back or quit |

### Sorting

| Key | Sessions sort column | Data sort column |
| --- | --- | --- |
| `1` | `STATE` | `NAME` |
| `2` | `SIZE` | `SIZE` |
| `3` | `UPDATED` | `UPDATED` |
| `4` | `NAME / INTRO` | `ACTION` / `STATUS` |
| `5` | `CWD` | — |
| `6` | `SRC` | — |
| `<` / `>` (`,` / `.`) | Previous / next sort column | Previous / next sort column |
| `o` | Toggle ascending `↑` / descending `↓` | Toggle ascending `↑` / descending `↓` |

### Session & Data actions

| Key | View | Action |
| --- | --- | --- |
| `a` | Sessions | Archive / unarchive (applies only to Codex sessions; unsupported providers are skipped and reported) |
| `d` | Sessions | Delete selected or marked sessions (routed by provider capability) |
| `r` | Sessions | Suspend TUI and resume the current session (omits `cwd` when the recorded directory no longer exists) |
| `d` | Data | On `action=会话`, jump to Sessions filtered to that provider sorted by size desc; on Claude `projects/<proj>`, run `purge` preview & cleanup |

Delete confirmation rules:

- **Official-only delete (Codex)**: `y` confirms, `N`/other cancels, `A` enables yes-to-all for subsequent official-only deletions in this process.
- **Any local delete (AGY / Claude with `--allow-local-delete`)**: **ignores** any prior `A` setting, displays an explicit warning about potential external index references, and requires explicit `y` / `Y` (`A` is ignored).
- **Claude project `purge`**: runs `claude purge --dry-run` first; only prompts on dry-run success and requires explicit `y` / `Y` (`A` is disabled).

## Data sources & environment variables

- **Codex**: connects to the shared app-server Unix WebSocket (`$CODEX_HOME/app-server-control/app-server-control.sock`) first, falls back to a temporary `codex app-server` over JSONL stdio, and finally falls back to scanning `sessions/` and `archived_sessions/`.
- **AGY**: scans `$AGY_HOME/brain/<id>` (default `~/.gemini/antigravity-cli/brain`), reading `.system_generated/logs/transcript.jsonl` (falling back to `transcript_full.jsonl` when truncated).
- **Claude Code**: scans `$CLAUDE_HOME/projects/<encoded-proj>/*.jsonl` (default `~/.claude/projects`) for summaries, working directories, and initial user prompts.

| Environment variable | Purpose |
| --- | --- |
| `CODEX_HOME` / `CODEX_BIN` | Override Codex data directory (default `~/.codex`) or `codex` executable |
| `AGY_HOME` / `AGY_BIN` | Override AGY data directory (default `~/.gemini/antigravity-cli`) or `agy` executable |
| `CLAUDE_HOME` / `CLAUDE_BIN` | Override Claude Code data directory (default `~/.claude`) or `claude` executable |
| `CODU_TIMEOUT` | Timeout in seconds for non-interactive provider operations; default `30` |

## Output fields

| Field | Meaning |
| --- | --- |
| `source` / `SOURCE` | Provider identifier: `codex`, `agy`, or `claude` |
| `state` / `STATE` | Session state (`active`, `archived`, `local`) |
| `status` / `STATUS` | Runtime status reported by app-server (`unknown` in file fallback) |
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

- Session `SIZE` estimates the session file/directory size and is not an exact prediction of reclaimed disk space.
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
