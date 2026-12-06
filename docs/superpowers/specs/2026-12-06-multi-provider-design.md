# `codu` Rust 重写与多 Provider 架构设计（Codex + AGY + Claude Code）

- **日期**：2026-12-06
- **分支 / Worktree**：`feat/multi-provider`（`.worktrees/multi-provider`）
- **状态**：待审阅

---

## 1. 背景与意图

`codu` 原本是用 Python 编写的本地 Codex 会话与 `$CODEX_HOME` 数据目录终端浏览器（`ncdu`/`top` 风格）。随着日常同时使用 **Codex**、**Antigravity CLI (`agy`)** 和 **Claude Code (`claude`)**，用户希望：

1. 将 `codu` 升级为统一管理 `codex`、`agy`、`claude` 的多 Provider 工具；
2. 直接切到 **Rust** 实现，获得更快的并发扫描/启动速度、零 Python 运行时依赖的单二进制分发（含 macOS / Linux / Windows x64 & ARM64 原生支持）以及更现代稳定的 TUI 体验（`ratatui` + `crossterm`）；
3. 延续 `codu` 最核心的安全原则：**默认严格只执行有官方契约的操作**，同时为清理超大旧会话提供显式开启的 `--allow-local-delete` 选项与严格路径防护。

---

## 2. 目标、非目标与反目标

### 目标（Goals）
1. **原生 Rust 单二进制**：基于同步 + 轻量线程模型（方案 R1），不引入 `tokio` 异步运行时，编译快、依赖精简。
2. **统一会话列表 + 工具筛选**：默认在同一张表中混排展示 `codex`、`agy`、`claude` 会话，增加 `SRC` 列标识来源；TUI 内按 `s` 循环切换来源筛选，CLI 支持可重复的 `--source`。
3. **多根目录数据视图**：`Tab` 切到 `[数据]` 视图后，顶层列出所有已启用工具的数据根目录（`$CODEX_HOME`、`$AGY_HOME`、`$CLAUDE_HOME`），进入后逐层浏览、估算分配块占用、查看用途说明与清理建议。
4. **能力分级与保守安全模型**：
   - 默认模式**严格只执行有官方契约的操作**：
     - `codex`：优先复用共享 `app-server` Unix socket WebSocket（`thread/list`、`thread/delete`），其次临时子进程 `codex app-server` JSONL stdio，不可用时回退扫描本地 JSONL；CLI 支持 `codex delete --force`、`archive`/`unarchive`、`resume`。
     - `claude`：官方 `claude --resume <id>`；数据视图项目目录支持官方 `claude purge --dry-run` 预览 + 确认后 `claude purge --yes`。
     - `agy`：官方 `agy --conversation <id>`（默认只读）。
   - 显式传入 `--allow-local-delete` 时，允许对无官方单会话删除命令的工具执行受限本地删除（`agy` 删除单个 `brain/<uuid>` 目录、`claude` 删除单个 `projects/<proj>/<uuid>.jsonl` 文件），必须通过严格路径 containment 校验并禁用 `A`（跳过后续确认）。
5. **跨工具并发扫描**：启动时使用 `std::thread` 并行扫描已启用的 Provider，同时在 stderr 展示平滑的动态进度提示（`--json`、`--plain` 或非 TTY 时静默）。

### 非目标（Non-Goals）
- 不管理纯云端/远程会话（仅扫描本机持久化存储）。
- 不直接修改任何 SQLite 数据库、`~/.claude.json` 或 AGY IDE/App 内部索引文件。
- 不为 `agy` 或 `claude` 模拟“归档/取消归档”。
- 本分支暂不直接推送 Homebrew tap 或发布正式 release（待合入主分支发版时再更新 CI 与 Formula）。

### 反目标（Anti-Goals）
- 绝不在未传 `--allow-local-delete` 时执行任何本地文件/目录删除。
- 绝不通过 shell 拼接外部命令参数（统一使用 `std::process::Command` 参数数组）。
- 绝不因为某一个工具未安装或数据目录不存在而报错退出（优雅返回 0 条会话）。
- 绝不破坏 Codex 删除“已发送请求超时或拒绝后不换路径重试”的安全语义。

---

## 3. 架构方案对比与决策

| 方案 | 说明 | 权衡 | 结论 |
| --- | --- | --- | --- |
| Python 单文件 / 分包扩展 | 在原 Python 版基础上扩展 | 开发快，但存在大目录扫描慢、Python 运行时依赖及 Windows ARM64 `windows-curses` 限制 | 未采用 |
| **Rust 方案 R1：同步 + 轻量线程** | `clap` + `ratatui`/`crossterm` + `serde_json` + `tungstenite` + 纯 Rust SQLite 头解析 + `std::thread` | 零异步运行时、编译快、二进制小、完美契合 `codu` I/O 特征 | **用户选定** |
| Rust 方案 R2：`tokio` 全异步 | 全链路 `tokio` + `tokio-tungstenite` | 依赖重、编译慢，当前不需要常驻事件流 | 未采用 |

---

## 4. 仓库结构与依赖

在 `feat/multi-provider` 分支中，将原 Python 源码与打包配置（`codu.py`、`test_codu.py`、`pyproject.toml`、`MANIFEST.in`、`codu` 脚本）替换为标准 Cargo 工程：

```text
Cargo.toml
src/
  main.rs                 # CLI 入口、多线程并行发现、进度条与输出分发
  cli.rs                  # clap 参数定义与环境变量解析
  models.rs               # ProviderKind, ProviderCapabilities, Session, DataEntry, SortKey
  fs_util.rs              # 分配块统计 data_size、纯 Rust SQLite 空闲页读取、路径与宽字符工具
  output.rs               # TSV / JSON 输出、StartupProgress 进度动画
  providers/
    mod.rs                # Provider trait 与注册表
    codex.rs              # CodexProvider (Unix WebSocket + stdio app-server + JSONL fallback + 数据视图)
    agy.rs                # AgyProvider (brain/<uuid> 扫描 + transcript 解析 + resume + opt-in 删除)
    claude.rs             # ClaudeProvider (projects/*/*.jsonl 扫描 + resume + purge + opt-in 删除)
  tui.rs                  # ratatui + crossterm 交互状态机与渲染
```

### `Cargo.toml` 核心依赖
- `clap = { version = "4", features = ["derive"] }`
- `ratatui = "0.29"` + `crossterm = "0.28"`
- `serde = { version = "1", features = ["derive"] }` + `serde_json = "1"`
- `tungstenite = { version = "0.26", default-features = false }`（仅需本地明文 WebSocket 帧协议，无需 TLS）
- `chrono = { version = "0.4", features = ["serde"] }`
- `unicode-width = "0.2"`
- `[dev-dependencies]`: `tempfile = "3"`

### 纯 Rust SQLite 空闲页估算（零 C 依赖）
读取主 `.sqlite` 文件前 100 字节只读头（不跟随符号链接、绝不触碰 `-wal`/`-shm`）：
- 校验魔数 `b"SQLite format 3\0"`（字节 `0..16`）；
- 读取大端 `u16` `page_size`（字节 `16..18`，值为 `1` 时表示 `65536`）；
- 读取大端 `u32` `freelist_count`（字节 `36..40`）；
- 返回 `Some(page_size as u64 * freelist_count as u64)`，失败则返回 `None`。

---

## 5. 核心数据模型与接口

### 5.1 `ProviderKind` 与 `ProviderCapabilities`

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    Codex,
    Agy,
    Claude,
}

#[derive(Debug, Clone, Copy)]
pub struct ProviderCapabilities {
    pub can_archive: bool,
    pub can_delete_official: bool,
    pub can_delete_local: bool,
    pub can_resume: bool,
    pub can_purge_project: bool,
}
```

| Provider | `can_archive` | `can_delete_official` | `can_delete_local` | `can_resume` | `can_purge_project` |
| --- | :---: | :---: | :---: | :---: | :---: |
| `codex` | `true` | `true` | `false` | `true` | `false` |
| `agy` | `false` | `false` | `true` | `true` | `false` |
| `claude` | `false` | `false` | `true` | `true` | `true` |

### 5.2 `Session` 与 `DataEntry`

```rust
#[derive(Debug, Clone, Serialize)]
pub struct Session {
    pub source: ProviderKind,
    pub updated: DateTime<Utc>,
    pub state: String,          // codex: "active" | "archived"; agy/claude: "local"
    pub status: String,         // codex app-server runtime status or "unknown"
    pub session_id: String,
    pub size_bytes: Option<u64>,
    pub size_error: Option<String>,
    pub title: String,
    pub cwd: String,
    pub path: Option<PathBuf>,
}
```
- 复合唯一键为 `(source, session_id)`，用于 TUI 多选标记（`HashSet<(ProviderKind, String)>`）与操作后光标定位。
- JSON 输出字段名与原 Python 版保持兼容（`updated` 输出本地时区 ISO-8601 字符串、`path` 为字符串或 `null`），新增 `"source"` 字段。

```rust
#[derive(Debug, Clone)]
pub struct DataEntry {
    pub source: ProviderKind,
    pub path: PathBuf,
    pub kind: &'static str,     // "目录" | "文件" | "链接"
    pub size_bytes: u64,
    pub updated: DateTime<Utc>,
    pub description: String,
    pub impact: String,
    pub basis: String,
    pub action: String,         // "只读" | "会话" | "核查" | "清理"
    pub complete: bool,
    pub purge_target: Option<String>,
}
```

### 5.3 `Provider` Trait

```rust
pub trait Provider: Send + Sync {
    fn kind(&self) -> ProviderKind;
    fn label(&self) -> &'static str;
    fn capabilities(&self) -> ProviderCapabilities;
    fn root_dir(&self) -> PathBuf;
    fn discover_sessions(
        &self,
        directory: Option<&Path>,
        progress: &dyn Fn(String),
    ) -> DiscoveryResult; // { sessions: Vec<Session>, fallback_note: Option<String> }
    fn delete_session(&self, session: &Session, allow_local_delete: bool) -> ActionResult;
    fn toggle_archive(&self, session: &Session) -> ActionResult;
    fn resume_command(&self, session: &Session) -> Result<Vec<String>, String>;
    fn list_data_entries(&self, directory: &Path) -> std::io::Result<Vec<DataEntry>>;
    fn data_advice(&self, entries: &[DataEntry]) -> Vec<String>;
    fn purge_project(&self, target_path: &str, dry_run: bool) -> ActionResult;
}
```

---

## 6. 各 Provider 详细规范

### 6.1 `CodexProvider`（`codex`）
- **环境变量**：`CODEX_HOME`（默认 `~/.codex`）、`CODEX_BIN`（默认 PATH 中 `codex`）、`CODU_TIMEOUT`（默认 `30.0` 秒）。
- **发现顺序**（完整保留原语义）：
  1. **共享 Unix Socket WebSocket**（仅 Unix）：连接 `$CODEX_HOME/app-server-control/app-server-control.sock`，通过 `tungstenite::client("ws://localhost/", unix_stream)` 升级并发送 `initialize` + `initialized`，三步共享 `min(2s, CODU_TIMEOUT)` 握手截止时间；随后用 `CODU_TIMEOUT` 分页请求 `thread/list`（`archived: false` / `true`，`limit: 200`，含全部 `APP_SERVER_SOURCE_KINDS`）。
  2. **临时子进程 stdio JSONL**：启动 `codex app-server`，独立线程读取 stdout 和排空 stderr（保留最后 100 行防止管道死锁），执行同样的 `initialize` + `thread/list` 分页，退出时优雅关闭 stdin 并在超时后 terminate/kill。
  3. **本地文件扫描回退**：读取 `$CODEX_HOME/session_index.jsonl` 获取 `/rename` 标题，递归扫描 `sessions/` 与 `archived_sessions/` 下的 `*.jsonl`，解析 `session_meta`、过滤注入前缀（`INJECTED_USER_PREFIXES` 与 `"Side conversation boundary."`）后的首条用户消息和最新时间戳。
- **删除**：优先连接共享 socket 发送 `thread/delete`；仅在建立连接/握手前失败才回退 `codex delete --force <id>`；请求已发出后的超时或服务拒绝绝不换路径重试。
- **归档/恢复**：`codex archive <id>` / `codex unarchive <id>`；`r` 启动 `codex resume <id>`。
- **数据视图**：完整保留 `DATA_DESCRIPTIONS`、`KNOWN_CACHE`、SQLite 空闲页建议以及 `sessions/` / `archived_sessions/` 跳转会话视图。

### 6.2 `AgyProvider`（`agy`）
- **环境变量**：`AGY_HOME`（默认 `~/.gemini/antigravity-cli`）、`AGY_BIN`（默认 PATH 中 `agy`）。
- **发现**：
  - 扫描 `$AGY_HOME/brain/` 的直接子目录（跳过非目录、符号链接与 `.` 开头目录）。
  - `session_id = dir_name`；`size_bytes` 通过 `data_size(conv_dir)` 统计目录树分配块（扫描不完整时 `size_bytes = None, size_error = Some("目录扫描不完整")`）。
  - 解析 `<conv_dir>/.system_generated/logs/transcript.jsonl`（缺失时回退读同目录 `<conv_dir>/.system_generated/logs/transcript_full.jsonl`）。每行 JSONL 为扁平顶层对象，包含 `type`（字符串，如 `"USER_INPUT"`、`"PLANNER_RESPONSE"`、`"SYSTEM_MESSAGE"`）、`source`（字符串，如 `"USER_EXPLICIT"`、`"MODEL"`）、`created_at`（ISO-8601 字符串，如 `"2026-12-05T16:44:30Z"`）和 `content`（纯字符串）：
    - `updated`：最新可解析的 `created_at`（回退为 transcript 或目录 `mtime`）；
    - `title`：首条 `type == "USER_INPUT"`（优先 `source == "USER_EXPLICIT"`）非空 `content`，剥离 `<USER_REQUEST>` 标签并折叠空白；缺失时 `"（无名称或简介）"`；
    - `cwd`：尽力从早期消息或元数据提取工作区路径，无法确定时为 `""`（传入 `directory` 精确过滤时，空 `cwd` 不匹配）。
  - `state = "local"`，`status = "unknown"`，`path = Some(conv_dir)`。
- **恢复**：`[agy_bin, "--conversation", session_id]`。
- **归档**：不支持。
- **删除**：
  - 默认（`allow_local_delete = false`）：拒绝并提示 `"AGY 暂无官方删除接口；如需本地删除请使用 --allow-local-delete"`。
  - 开启 `--allow-local-delete`：校验 `path` 非符号链接、为目录、且 `path.parent().canonicalize() == (root / "brain").canonicalize()`，通过后 `fs::remove_dir_all(path)`。
- **数据视图**：识别 `brain/`（`action = "会话"`，跳转至 `agy` 筛选的会话列表按大小排序）、`settings.json`、`mcp/`、`skills/`、`plugins/`、`logs/` 等，全部只读。

### 6.3 `ClaudeProvider`（`claude`）
- **环境变量**：`CLAUDE_HOME`（默认 `~/.claude`）、`CLAUDE_BIN`（默认 PATH 中 `claude`）。
- **发现**：
  - 扫描 `$CLAUDE_HOME/projects/*/*.jsonl`（仅直接位于各项目目录下的非符号链接 `.jsonl` 文件）。
  - 逐行解析 JSON（忽略损坏行）：
    - `session_id`：首个非空 `sessionId`，缺失回退 `file_stem`；
    - `cwd`：首个非空 `cwd`，缺失为 `""`；
    - `updated`：最新 `timestamp`（回退为文件 `mtime`）；
    - `title`：优先最后一条 `type == "summary"` 的 `summary` 字段；否则首条非 `isMeta` 的 `type == "user"` 文本（兼容 `message.content` 为字符串或文本块数组）；缺失时 `"（无名称或简介）"`；
    - `size_bytes`：文件 `len()`；`state = "local"`；`status = "unknown"`。
  - 若传入 `directory`，按 `canonical_directory(cwd) == directory` 精确匹配；同 `session_id` 保留 `updated` 最新记录。
- **恢复**：`[claude_bin, "--resume", session_id]`。
- **归档**：不支持。
- **单会话删除**：
  - 默认（`allow_local_delete = false`）：拒绝并提示 `"Claude Code 暂无官方单会话删除接口；可在数据视图使用项目级 purge，或加 --allow-local-delete"`。
  - 开启 `--allow-local-delete`：校验 `path` 非符号链接、为 `.jsonl` 文件、且 `path.parent().parent().canonicalize() == (root / "projects").canonicalize()`，通过后 `fs::remove_file(path)`。
- **项目级官方清理（数据视图）**：
  - 进入 `$CLAUDE_HOME/projects/` 后，对每个项目目录从其 `.jsonl` 解析真实 `cwd` 填入 `purge_target` 并设 `action = "清理"`（无法解析则降级 `"只读"`）。
  - 对该目录按 `d`：先执行 `[claude_bin, "purge", "--dry-run", purge_target]`，将预览输出展示给用户做 `y/N` 确认（不支持 `A`），确认后执行 `[claude_bin, "purge", "--yes", purge_target]`，刷新数据视图，并同步从内存中移除 `source == Claude` 且规范化 `cwd` 与 `purge_target` 匹配的会话（及对应多选标记），避免切回会话视图出现幽灵条目（设计默认决策）。
- **数据视图**：识别 `projects/`（按 `Enter`/`l` 进项目目录以便执行 `purge`，按 `d` 跳至 `claude` 筛选的会话视图按大小排序）、`settings.json`、`todos/`、`plans/`、`file-history/`、`debug/`、`plugins/`、`skills/`、`cache/` 等，全部只读。

---

## 7. CLI 与非交互输出

```text
usage: codu [OPTIONS] [DIRECTORY]

Options:
  --json                 输出完整 JSON（包含 source、size_bytes、path）
  --plain                输出制表符分隔列表
  --source <SOURCE>      筛选来源（codex|agy|claude，可重复；默认全部）
  --allow-local-delete   允许对无官方删除命令的工具执行受限本地删除
  --verbose              在 stderr 输出各 Provider 的回退或告警信息
  --version              显示版本
```

- 非 TTY（管道/重定向）自动回落为 `--plain`。
- `--plain` 表头：`SOURCE\tSTATE\tSTATUS\tUPDATED\tSESSION_ID\tSIZE\tNAME / INTRO\tCWD`。

---

## 8. TUI 交互设计（`ratatui` + `crossterm`）

### 8.1 布局
- **顶栏**：`codu │ [会话] [数据]`，开启 `--allow-local-delete` 时右侧醒目标注 `[允许本地删除]`。
- **上下文栏**：
  - 会话视图：`全部会话 42/42 [筛选:全部] (codex:20 agy:12 claude:10)` + 搜索词 | `已知大小 ...  排序 updated↓`
  - 数据视图：顶层虚拟根显示 `数据根目录（3 个工具）`，进入某工具后显示缩短后的目录路径 + 总大小 + 排序。
- **会话表格列**：`  SRC    STATE     SIZE UPDATED           NAME / INTRO           CWD`
  - 宽字符裁剪使用 `unicode-width`；`CWD` 保留路径末尾以便区分项目。

### 8.2 快捷键
- **通用**：`Tab` 切换会话/数据视图、`↑`/`↓`/`j`/`k`/`J`/`K` 移动、`PgUp`/`PgDn`/`g`/`G`/`Home`/`End` 翻页跳转、`/` 搜索、`Esc` 返回或清除搜索、`?` 帮助、`q` 返回或退出。
- **会话视图**：
  - `s`：循环切换来源筛选（`全部 → codex → agy → claude → 全部`，仅在已启用来源间循环）；
  - `1–6`：按 `STATE` / `SIZE` / `UPDATED` / `NAME` / `CWD` / `SOURCE` 排序；`<`/`>`（`,`/`.`）左右切换排序列；`o` 切换升降序；
  - `Space`：标记/取消标记多选；
  - `Enter`/`l`/`→`：打开会话详情（显示 `Source`、允许操作提示及全部元数据）；
  - `r`：暂停 TUI（离开 alternate screen & raw mode），执行对应工具的 `resume` 命令，退出后恢复 TUI；
  - `a`：仅对支持归档的选中会话执行归档/恢复，跳过不支持的工具并在状态栏报告；
  - `d`：
    - 先将选中目标拆分为“官方删除（`codex`）”、“本地删除（`agy`/`claude` 且已开启 `--allow-local-delete`）”和“不支持删除（未开启 `--allow-local-delete` 的 `agy`/`claude`）”；
    - 若可执行删除的目标为空 → 直接提示原因，不弹窗；
    - 若仅含官方删除（允许同时存在被跳过的不支持目标，设计默认决策：与 `a` 一致，仅对可删子集弹窗并注明跳过数量）→ 弹出 `[y/N/A=本次运行以后全部是]` 确认，完成后在状态栏汇报删除与跳过数量；
    - 只要本次可执行目标中包含本地删除 → 弹出明确警告 `[y/N]`，**禁用 `A`（全部确认），且忽略此前在纯 Codex 删除中勾选过的 `A` 状态**，始终要求逐次 `y` 确认。
- **数据视图**：
  - 顶层列出已启用 Provider 根目录；`Enter`/`l`/`→` 进入，`h`/`←`/`Backspace` 返回上级（在工具根目录按 `h` 返回顶层 Provider 列表）；
  - `i` 查看说明/依据/删除影响；`R` 查看当前工具的空间建议；`1–4` 排序；
  - `d`：在 `sessions/`、`archived_sessions/`、`brain/`、`projects/`（顶层）跳转到对应工具按大小排序的会话视图；在 Claude `projects/<proj>/` 子目录触发官方 `claude purge --dry-run` + 确认清理；其余一切只读。

---

## 9. 测试策略

使用 `cargo test` 建立覆盖全面、不依赖真实本机数据目录与真实 TTY 的自动化测试：
1. **核心工具测试**：`data_size` 硬链接去重与不跟随符号链接、纯 Rust `sqlite_free_bytes` 读取真实临时 SQLite 头文件（验证 freelist 估算且不修改文件/WAL）、宽字符 `fit_text`/`fit_text_end` 裁剪。
2. **`CodexProvider` 测试**：临时 Unix socket WebSocket 假服务（握手超时、分页、`thread/delete` 不重试）、假 stdio `app-server`（大 stderr 排空、超时清理进程）、JSONL 回退与 `session_index.jsonl` 标题覆盖。
3. **`AgyProvider` 测试**：`brain/<uuid>` 扫描、`transcript.jsonl` 与 `<USER_REQUEST>` 提取、不完整目录标记、`--conversation` 恢复命令、默认拒绝删除、opt-in 本地删除与符号链接/越界路径 containment 防护。
4. **`ClaudeProvider` 测试**：`projects/*/*.jsonl` 扫描、`summary` 优先于首条 `user`、多块 `content` 解析、`--resume` 命令、默认拒绝单会话删除、opt-in 本地删除与 containment 防护、数据视图 `claude purge --dry-run` 与 `--yes` 流程。
5. **TUI 状态机与 CLI 测试**：过滤/排序/`s` 循环切换、混合多选下 `a`/`d` 行为（验证含本地删除时 `A` 不生效）、多根目录数据视图导航、`--plain` 与 `--json` 输出校验。

---

## 10. 留给实现者决定的细节（What's Left to the Builder）

- `AgyProvider` 从 `transcript.jsonl` 启发式提取 `cwd` 的具体正则/字段策略（确保只接受存在的绝对路径或可靠字段，不误报）；
- `ratatui` 配色/高亮细节（保持默认终端主题友好、高对比度，类似 `ncdu` 的反色选中行）；
- `AgyProvider` 与 `ClaudeProvider` 数据视图 `DATA_DESCRIPTIONS` 的具体中文说明文案；
- README 更新的范围（在分支中同步更新为 Rust 构建与多 Provider 使用文档）。
