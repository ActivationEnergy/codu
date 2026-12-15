# codu

[简体中文](README.md) | [English](README.en.md)

一个用 Rust 编写、面向本地 **Codex**、**AGY**（Antigravity）和 **Claude Code** 会话与数据目录的终端浏览器，另支持按需只读浏览 **DeepSeek Harness（DSH）**。它借鉴 `ncdu` 和 `top` 的交互方式，让你在单一界面中查看、筛选、排序和清理多工具会话，并逐层浏览各工具的数据目录。

[四端功能矩阵、验证依据与使用边界](docs/capabilities.md) · [DeepSeek Harness（DSH）接入依据](docs/dsh-feasibility.md)

> [!WARNING]
> 本项目目前处于实验阶段。删除是永久操作；使用前请先阅读[安全模型](#安全模型)与[已知限制](#已知限制)。

本项目不是 OpenAI、Google、Anthropic 或 DeepSeek 官方项目，也不隶属于上述公司。

## 功能

- **单二进制 Rust + `ratatui` 终端界面**：支持方向键与 `j` / `k` 导航，跨 macOS / Linux / Windows 终端
- **智能排序**。并行扫描默认三端，当前目录的会话置顶，组内按更新时间倒序。无匹配时全局按时间倒序。
- **快速定位**。按 `s` 切换来源，`f` 切换筛选，`/` 输入多个关键词。按 `Enter` 预览，详情内的 `r` 和 `d` 只操作当前会话。
- **多根目录数据视图**：`Tab` 在会话与数据视图间切换；启用多个工具时，数据视图顶层列出各工具数据根目录（`$CODEX_HOME`、`$AGY_HOME`、`$CLAUDE_HOME`），`Enter` 进入逐层浏览，`h`/`←` 返回上级
- **Claude Code 项目级清理（`purge`）**：在 Claude 数据视图进入 `projects/` 后，对具体项目按 `d` 先执行 `claude purge --dry-run` 预览，确认后执行 `claude purge --yes` 并同步移除内存中的对应会话
- **删除方式**。列表中 `STATUS` 显示运行状态，`DEL` 显示删除条件。Codex 和 AGY 主记录使用官方接口，Claude 单会话文件及 AGY 孤儿目录需要显式本地授权。
- **会话恢复与导出**：按 `r` 恢复支持直接打开的会话；支持 `--plain`（TSV）与 `--json` 非交互输出

## 找回 DeepSeek Harness 对话

v0.5.0 新增 DSH 只读来源。默认仍加载 Codex、AGY 和 Claude Code。混合浏览时请显式列出需要的来源。

```console
codu --source dsh
codu --source dsh -q "cwd:. 导出"
codu --source codex --source agy --source claude --source dsh
codu --source dsh --json
```

1. 按 `/` 搜标题、目录或 ID。按 `Enter` 核对开场提问。带星号的是日志修改时间，缺失时按创建时间排序。没有可信标题时显示 ID 末 8 位。
2. 本地 macOS 在 DSH 列表或详情按 `c` 复制完整 ID。远程终端、其他系统或剪贴板失败时，可从详情手动选取。粘贴到 DSH 侧栏搜索，找不到时检查工作区和归档筛选。
3. `r` 只显示查找说明。codu 不启动 DSH、不发起任务、不修改归档或删除日志。开启 `--allow-local-delete` 也不例外。混合批次跳过 DSH，光标在 DSH 上时不会归档或删除其他标记项。

仅支持本地 v4 格式的 `session.v4.jsonl[.zstd]`。列表读取头部与兼容的标题缓存。继承记录、超限或损坏的日志可能无法展示开场提问。运行状态未探测。只读浏览无需安装 DSH，源码构建需要 C 编译器以编译随包提供的 Zstandard 库。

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
# 浏览默认工具（codex、agy、claude）的会话
codu

# 仅浏览指定来源（可重复）
codu --source codex --source claude

# 仅浏览工作目录完全匹配的会话
codu /path/to/project

# 多个条件需同时匹配。cwd:. 代表当前目录
codu --json -q "src:agy status:idle cwd:."

# 允许本地清理 Claude 单会话文件和 AGY 孤儿目录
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
| `--source <SOURCE>` | 可重复选择 codex、agy、claude 或 dsh。默认不加载 DSH。 |
| `-q`, `--query` | 空格分隔的条件同时生效，支持 `src:`、`status:`、`state:`、`cwd:`、`del:` |
| `--allow-local-delete` | 授权本地删除 Claude 单会话文件和 AGY 孤儿目录 |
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
| `f` | 切换全部、当前目录、可删、运行中 |
| `Ctrl+R` | 刷新会话或当前数据目录，恢复会话返回时自动刷新该来源 |
| `/` | 搜索当前视图，按 `Enter` 确认 |
| `Esc` | 关闭详情；取消搜索或清空当前筛选 |
| `Space` | 会话视图标记 / 取消标记会话（供批量 `a` / `d` 操作） |
| `Enter` / `l` / `→` | 打开会话详情，或在数据视图进入目录 / 查看文件说明 |
| `h` / `←` / `Backspace` | 数据视图返回上级目录（在单工具根目录时返回多工具顶层） |
| `i` / `R` | 数据视图查看当前项详情 / 查看当前工具清理建议 |
| `?` / `q` | 打开帮助 / 返回或退出 |

### 排序

| 按键 | 会话视图排序列 | 数据视图排序列 |
| --- | --- | --- |
| `0` | Smart | — |
| `1` | `STATUS` | `NAME` |
| `2` | `DEL` | `SIZE` |
| `3` | `SIZE` | `UPDATED` |
| `4` | `UPDATED` | `ACTION` / `STATUS` |
| `5` | `NAME / INTRO` | — |
| `6` | `CWD` | — |
| `7` | `SRC` | — |
| `<` / `>`（`,` / `.`） | 切换上一列 / 下一列 | 切换上一列 / 下一列 |
| `o` | 切换正序 `↑` / 倒序 `↓` | 切换正序 `↑` / 倒序 `↓` |

### 会话与数据操作

| 按键 | 视图 | 操作 |
| --- | --- | --- |
| `a` | 会话 | 归档 / 恢复（仅作用于支持归档的 Codex 会话，其余自动跳过并报告数量） |
| `d` | 会话 | 删除选中或全部已标记会话（按工具能力分流确认） |
| `r` | 会话 | 暂挂 TUI 并恢复当前会话（工作目录不存在时自动回退为无 cwd 启动）  · DSH 仅显示查找提示 |
| `d` | 数据 | `action=会话` 跳转对应工具的会话视图（按大小倒序）；Claude `projects/<proj>` 执行 `purge` 预览与清理 |

### 删除确认

- 仅限可见、状态已知的官方删除支持 `A` 自动确认。运行中禁止删除。复核时由空闲变为未知会中止操作，请刷新后重新确认。
- 含本地、运行状态未知或筛选隐藏的目标时，每次都要按 `y` 或 `Y` 确认。
- Claude 项目清理会校验预览对应的项目目录，确认时再次预览并检查活跃会话。无法验证目录或活跃列表时中止。

## 数据来源与环境变量

- **Codex**：优先连接共享 app-server Unix WebSocket（`$CODEX_HOME/app-server-control/app-server-control.sock`），失败时启动临时 `codex app-server`（JSONL stdio），仍不可用时回退扫描 `sessions/` 与 `archived_sessions/`。
- **AGY** 合并 `conversations/*.pb` 与 `brain/<id>`。官方清理会保留残余的 `brain/` 目录。非默认根目录禁用官方操作。
- **Claude Code**：扫描 `$CLAUDE_HOME/projects/<encoded-proj>/*.jsonl`（默认 `~/.claude/projects`），读取摘要、工作目录与首条用户消息。

| 环境变量 | 用途 |
| --- | --- |
| `CODEX_HOME` / `CODEX_BIN` | 覆盖 Codex 数据目录（默认 `~/.codex`）或 `codex` 可执行文件 |
| `AGY_HOME` / `AGY_BIN` | 覆盖 AGY 数据目录（默认 `~/.gemini/antigravity-cli`）或 `agy` 可执行文件 |
| `CLAUDE_HOME` / `CLAUDE_BIN` | 浏览根目录依次取 `CLAUDE_HOME`、`CLAUDE_CONFIG_DIR`、`~/.claude`。与 CLI 实际配置目录不一致时禁用官方操作。 |
| `DSH_HOME` | DSH 根目录，默认 `~/.dsh`。数据视图限定在 `sessions/`。 |
| `CODU_TIMEOUT` | 非交互子进程与 app-server 操作超时秒数；默认 `30` |

## 输出字段

| 字段 | 含义 |
| --- | --- |
| `source` / `SOURCE` | `codex`, `agy`, `claude`, `dsh` |
| `state` / `STATE` | 会话状态（如 `active`、`archived`、`local`） |
| `status` | 来源状态，仅 JSON |
| `runtime_state` / `STATUS` | TSV 第 3 列已改为规范状态，包含 running、idle、archived、orphan、unknown |
| `delete_mode` / `DELETABLE` | TSV 新增第 9 列，表示官方、本地、运行中禁删、需授权或不可用 |
| `deletable`、`delete_reason`、`can_resume`、`is_current_dir` | JSON 中的策略判断、原因、恢复能力及当前目录标记 |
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

- AGY 与 Claude 批量删除的复核结果最多复用 2 秒。外部 CLI 不保证检查和删除原子执行。请勿在清理过程中并发恢复同一会话。
- 会话大小为估算值。可删性和恢复能力描述策略，执行仍依赖工具可用。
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
