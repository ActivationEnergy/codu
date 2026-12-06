# codu

[简体中文](README.md) | [English](README.en.md)

一个用 Rust 编写、面向本地 **Codex**、**AGY**（Antigravity）和 **Claude Code** 会话与数据目录的终端浏览器。它借鉴 `ncdu` 和 `top` 的交互方式，让你在单一界面中查看、筛选、排序和清理多工具会话，并逐层浏览各工具的数据目录。

> [!WARNING]
> 本项目目前处于实验阶段。删除是永久操作；使用前请先阅读[安全模型](#安全模型)与[已知限制](#已知限制)。

本项目不是 OpenAI、Google 或 Anthropic 官方项目，也不隶属于上述公司。

## 功能

- **单二进制 Rust + `ratatui` 终端界面**：支持方向键与 `j` / `k` 导航，跨 macOS / Linux / Windows 终端
- **多工具并行发现**：启动时通过多线程并行扫描 Codex、AGY 和 Claude Code 会话，按最近更新时间倒序汇总
- **来源筛选与排序**：会话表内置 `SRC` 列，按 `s` 循环切换来源（全部 / Codex / AGY / Claude），按 `1`–`6` 按状态、大小、更新时间、名称、工作目录或来源排序
- **多根目录数据视图**：`Tab` 在会话与数据视图间切换；启用多个工具时，数据视图顶层列出各工具数据根目录（`$CODEX_HOME`、`$AGY_HOME`、`$CLAUDE_HOME`），`Enter` 进入逐层浏览，`h`/`←` 返回上级
- **Claude Code 项目级清理（`purge`）**：在 Claude 数据视图进入 `projects/` 后，对具体项目按 `d` 先执行 `claude purge --dry-run` 预览，确认后执行 `claude purge --yes` 并同步移除内存中的对应会话
- **安全分层的删除模型**：Codex 默认使用官方接口删除；AGY / Claude Code 单会话本地删除默认禁用，需显式传入 `--allow-local-delete`，并在顶部显示 `[允许本地删除]` 徽标
- **会话恢复与导出**：按 `r` 直接恢复选中会话；支持 `--plain`（TSV）与 `--json` 非交互输出

## 要求

| 项目 | 要求 |
| --- | --- |
| Rust 工具链（源码构建） | Rust 1.88+（2024 edition）与 `cargo` |
| 本地工具（按需） | `codex`、`agy`、`claude` 中的任意一个或多个 |
| 交互终端 | 支持 ANSI/UTF-8 的 macOS、Linux 或 Windows Terminal |

`--plain` 和 `--json` 不依赖全屏终端。缺少某个工具的数据目录或 CLI 时会自动跳过，不会阻塞其他工具。

## 安装与构建

### 从源码构建（Rust）

```console
cargo build --release
./target/release/codu --version
```

或直接安装到 Cargo bin 目录：

```console
cargo install --path .
codu --version
```

### Homebrew（macOS）

```console
brew tap ActivationEnergy/tap
brew install codu
```

## 快速开始

```console
# 浏览全部工具（codex、agy、claude）的会话
codu

# 仅浏览指定来源（可重复）
codu --source codex --source claude

# 仅浏览工作目录完全匹配的会话
codu /path/to/project

# 允许对无官方单会话删除命令的工具（agy / claude）执行受限本地删除
codu --allow-local-delete

# 制表符分隔输出 / JSON 输出
codu --plain
codu --source agy --json
```

`DIRECTORY` 可以是绝对路径、相对路径或包含 `~` 的路径，规范化后与会话工作目录精确匹配。当 stdin 或 stdout 不是终端（例如接入管道）时，自动退化为 `--plain` 输出。

## 命令行参数

```text
Usage: codu [OPTIONS] [DIRECTORY]
```

| 参数 | 说明 |
| --- | --- |
| `DIRECTORY` | 可选。仅列出工作目录完全匹配的会话 |
| `--source <SOURCE>` | 筛选来源（`codex` \| `agy` \| `claude`，可重复；默认全部） |
| `--allow-local-delete` | 允许对无官方删除命令的工具执行受限本地文件/目录删除 |
| `--plain` | 输出制表符分隔列表，不进入全屏界面 |
| `--json` | 输出完整 JSON（包含 `source`、`size_bytes`、`path`） |
| `--verbose` | 在 stderr 输出各 Provider 的回退或告警信息 |
| `-V`, `--version` | 显示 codu 版本 |
| `-h`, `--help` | 显示帮助 |

## 交互快捷键

### 浏览与筛选

| 按键 | 操作 |
| --- | --- |
| `↑` / `↓`, `j` / `k` | 上下移动 |
| `PgUp` / `PgDn`, `g` / `G` | 翻页 / 首尾跳转 |
| `Tab` | 切换会话与数据视图（分别保留排序、搜索与位置） |
| `s` | 会话视图循环切换来源筛选（全部 → 各启用工具 → 全部） |
| `/` | 搜索当前视图，输入后 `Enter` 确认 |
| `Esc` | 关闭详情；取消搜索或清空当前筛选 |
| `Space` | 会话视图标记 / 取消标记会话（供批量 `a` / `d` 操作） |
| `Enter` / `l` / `→` | 打开会话详情，或在数据视图进入目录 / 查看文件说明 |
| `h` / `←` / `Backspace` | 数据视图返回上级目录（在单工具根目录时返回多工具顶层） |
| `i` / `R` | 数据视图查看当前项详情 / 查看当前工具清理建议 |
| `?` / `q` | 打开帮助 / 返回或退出 |

### 排序

| 按键 | 会话视图排序列 | 数据视图排序列 |
| --- | --- | --- |
| `1` | `STATE` | `NAME` |
| `2` | `SIZE` | `SIZE` |
| `3` | `UPDATED` | `UPDATED` |
| `4` | `NAME / INTRO` | `ACTION` / `STATUS` |
| `5` | `CWD` | — |
| `6` | `SRC` | — |
| `<` / `>`（`,` / `.`） | 切换上一列 / 下一列 | 切换上一列 / 下一列 |
| `o` | 切换正序 `↑` / 倒序 `↓` | 切换正序 `↑` / 倒序 `↓` |

### 会话与数据操作

| 按键 | 视图 | 操作 |
| --- | --- | --- |
| `a` | 会话 | 归档 / 恢复（仅作用于支持归档的 Codex 会话，其余自动跳过并报告数量） |
| `d` | 会话 | 删除选中或全部已标记会话（按工具能力分流确认） |
| `r` | 会话 | 暂挂 TUI 并恢复当前会话（工作目录不存在时自动回退为无 cwd 启动） |
| `d` | 数据 | `action=会话` 跳转对应工具的会话视图（按大小倒序）；Claude `projects/<proj>` 执行 `purge` 预览与清理 |

删除确认规则：

- **纯官方删除（Codex）**：支持 `y` 确认、`N`/其他键取消、`A`（本次运行后续纯官方删除自动确认）。
- **含本地删除（AGY / Claude，`--allow-local-delete`）**：始终忽略此前的 `A`，强制弹窗警示“含本地文件/目录删除，可能遗留外部索引引用”，仅接受 `y` / `Y` 确认，按 `A` 无效。
- **Claude 项目 `purge`**：先执行 `claude purge --dry-run`，仅在成功时弹窗展示预览并要求显式 `y` / `Y` 确认（不支持 `A`）。

## 数据来源与环境变量

- **Codex**：优先连接共享 app-server Unix WebSocket（`$CODEX_HOME/app-server-control/app-server-control.sock`），失败时启动临时 `codex app-server`（JSONL stdio），仍不可用时回退扫描 `sessions/` 与 `archived_sessions/`。
- **AGY**：扫描 `$AGY_HOME/brain/<id>`（默认 `~/.gemini/antigravity-cli/brain`），解析 `.system_generated/logs/transcript.jsonl`（必要时回退 `transcript_full.jsonl`）。
- **Claude Code**：扫描 `$CLAUDE_HOME/projects/<encoded-proj>/*.jsonl`（默认 `~/.claude/projects`），读取摘要、工作目录与首条用户消息。

| 环境变量 | 用途 |
| --- | --- |
| `CODEX_HOME` / `CODEX_BIN` | 覆盖 Codex 数据目录（默认 `~/.codex`）或 `codex` 可执行文件 |
| `AGY_HOME` / `AGY_BIN` | 覆盖 AGY 数据目录（默认 `~/.gemini/antigravity-cli`）或 `agy` 可执行文件 |
| `CLAUDE_HOME` / `CLAUDE_BIN` | 覆盖 Claude Code 数据目录（默认 `~/.claude`）或 `claude` 可执行文件 |
| `CODU_TIMEOUT` | 非交互子进程与 app-server 操作超时秒数；默认 `30` |

## 输出字段

| 字段 | 含义 |
| --- | --- |
| `source` / `SOURCE` | 来源工具：`codex`、`agy` 或 `claude` |
| `state` / `STATE` | 会话状态（如 `active`、`archived`、`local`） |
| `status` / `STATUS` | 运行状态（app-server 上报，文件回退时为 `unknown`） |
| `updated` / `UPDATED` | 最近更新时间（本地时区） |
| `session_id` / `SESSION_ID` | 会话 / 线程 ID |
| `size_bytes` / `SIZE` | 会话磁盘大小；未知时 JSON 为 `null`，表格为 `?` |
| `size_error` | 大小未知原因（仅 JSON） |
| `title` / `NAME / INTRO` | 标题或首条用户请求摘要 |
| `cwd` / `CWD` | 工作目录 |
| `path` | 会话本地文件或目录路径（仅 JSON） |

## 安全模型

- 浏览、筛选与导出默认只读。
- Codex 删除优先走共享 app-server `thread/delete`，否则走 `codex delete --force <UUID>`；拒绝或超时不跨路径重试。
- AGY 与 Claude Code 单会话本地删除默认拒绝，仅在 `--allow-local-delete` 下允许，且严格校验目标位于合法父目录内并拒绝删除符号链接。
- 数据视图对配置、凭据、SQLite 数据库及未核实缓存保持只读；仅 Claude `projects/<proj>` 支持官方 `claude purge`。
- 所有外部 CLI 均通过参数数组调用，不经 shell 拼接。

## 已知限制

- 会话 `SIZE` 为单会话文件/目录估算值，不等同于删除后释放的精确磁盘空间。
- 本地删除（AGY / Claude 单会话）仅删除磁盘文件或目录，可能遗留工具外部索引引用。
- SQLite 空闲页估算基于只读主文件头，不含尚未 checkpoint 的 WAL 内容。

## 开发与验证

```console
cargo test
cargo clippy --all-targets -- -D warnings
cargo build --release
```

## 许可证

本项目采用 [MIT License](LICENSE)。
