# `codu` 会话状态、可删性与查找恢复体验升级设计

- **日期**：2026-12-14
- **基准分支**：`dev`（在 `v0.4.0` Rust 多 Provider 架构之上迭代）
- **状态**：已完成多轮对抗式审查与外部复审修订，待用户最终确认

---

## 1. 背景与意图

`codu` 已完成从 Python 到 Rust（`ratatui` + `crossterm`）的重构，初步支持同时浏览 **Codex**、**AGY（Antigravity CLI）** 和 **Claude Code** 的本地会话与数据目录。但在实际高频使用中，围绕用户最核心的两个场景仍有明显短板：

1. **核心场景一：查找并重新恢复目标会话**
   - 现有 `/` 仅支持单字串包含匹配，面对大量会话时过滤效率不足；
   - 默认只按全局更新时间排序，用户在某个项目目录下启动 `codu` 时，当前目录的会话容易被其他项目的近期会话淹没；
   - 详情页缺少近期对话片段预览，难以在恢复前二次确认目标会话，且从恢复会话退出返回后状态不刷新。
2. **核心场景二：一眼看清会话当前状态与能否删除，并及时清理无用会话**
   - TUI 主列表只显示 `STATE` 列，Codex 的实时运行状态被藏在详情弹窗中；AGY 和 Claude 的 `state`/`status` 写死为 `local`/`unknown`，用户无法判断会话是否正在运行；
   - 主列表没有直接展示“能不能删、走官方还是本地、为什么不能删”，需要试探按 `d` 才能得知；
   - 实测本机 CLI 已提供两项 2026-12-06 初版设计未利用的官方能力：
     - `agy conversations list --limit 0` 可直接读取 `conversations/*.pb` 获取官方 `STATUS` 与标题，`agy conversations clean --yes -- <id>` 可官方删除会话主文件（并保留 `brain/<id>` 产物目录）；
     - `claude agents --json` 可直接获取当前活跃的交互式与后台 Claude 会话运行状态。

本次设计旨在补齐三端实时状态与官方删除能力，强化搜索、智能排序与预览闭环，同时把**删除目标、数据目录、运行状态与用户确认**四者严格对齐。

---

## 2. 目标、非目标与反目标

### 目标（Goals）
1. **统一规范的会话状态**：在三端会话上建立统一的 `SessionRuntimeState`（`running` / `idle` / `archived` / `orphan` / `unknown`），并在主列表、详情页、`--plain` 与 `--json` 中清晰展示。无法可靠证明为空闲的状态（如 Codex `notLoaded`/`systemError`、探测失败或不完整解析）一律保守归为 `unknown`。
2. **明确的“可删性”判定与安全分层（方案 A）**：
   - **数据目录一致性前置条件**：对 AGY 和 Claude 的一切官方 CLI 操作（状态探测、官方删除、项目级 `purge` 及 `resume` 恢复），必须先验证 `codu` 正在浏览的数据根目录与目标 CLI 实际读写的数据根目录一致，不一致时明确拒绝，绝不误操作默认目录。
   - **Codex**：非运行态默认支持官方删除（共享 `app-server` `thread/delete` 或 `codex delete --force`）；运行中会话默认禁删（同时禁归档）。
   - **AGY**：升级为默认支持官方删除（`agy conversations clean --yes -- <id>`），且执行前必须校验精确目标存在且无同前缀冲突，执行后核实磁盘 `.pb` 确实已删除；运行中会话默认禁删；若仅剩 `brain/<id>` 无 `.pb` 记录，则标识为 `orphan`（不可恢复），仅在开启 `--allow-local-delete` 时允许本地清理目录。
   - **Claude Code**：仍保留 `--allow-local-delete` 门槛用于单会话 `.jsonl` 删除（数据视图保留官方项目级 `claude purge`，且在 `ClaudeProvider::purge_project` 层做根目录一致性校验与实时运行态拦截）；运行中会话默认禁删。
   - 主列表新增 `DEL` 列直观展示每条会话的可删状态（`官方` / `本地` / `需授权` / `禁删` / `不可删`），详情页说明具体原因。
3. **智能默认排序（当前目录优先）**：启动时读取当前工作目录；若存在工作目录匹配的会话，自动将其置顶（组内按更新时间倒序），其余会话紧随其后（按更新时间倒序）；若当前目录无匹配会话（或 `current_dir()` 不可用），自然退化为全局按更新时间倒序。
4. **更方便的搜索、筛选与恢复闭环**：
   - `/` 支持空格多关键词 `AND` 搜索及快捷限定词（`src:`、`status:`、`state:`、`del:`、`cwd:`）；CLI 支持 `-q/--query` 预填搜索词；
   - 新增 `f` 快速切换筛选（全部 / 当前目录 / 可删除 / 运行中）；
   - `Enter` 详情页按需有界读取最近对话预览，并支持在详情页内直接按 `r` 恢复或 `d` 删除当前查看会话；
   - `r` 恢复会话返回 TUI 后自动刷新该来源会话列表（保持 CLI `DIRECTORY` 过滤与筛选排序条件），支持 `Ctrl+R` 手动刷新全部来源。

### 非目标（Non-Goals）
- 不覆盖 Antigravity 桌面版/IDE（本次聚焦 `agy` CLI 的 `~/.gemini/antigravity-cli`，如后续需要可独立扩展为新 Provider 或多路径扫描）。
- 不强制删除正在运行的会话（本次不引入 `--force-delete-running` 之类危险开关）。
- 不尝试在外部 CLI 之上伪造操作系统级原子锁（见第 3 节保证边界说明）。
- 不放宽现有数据视图（`[数据]`）的只读保护策略（仅增强 Claude `purge` 的根目录一致性校验与实时运行态拦截）。
- 不将启动流程改为异步动态跳动刷新。

### 反目标（Anti-Goals）
- 绝不在未传 `--allow-local-delete` 时执行任何本地文件/目录删除（Claude 单会话 `.jsonl` 或 AGY `orphan` `brain/<id>` 目录）。
- 绝不在检测到会话为 `running` 时允许通过 `codu` 删除（或项目级 `purge`）该会话；TUI、删除前实时复核与 Provider 执行层均须拦截。
- 绝不在包含以下任一高风险条件时允许 `A`（全部确认）跳过确认弹窗：
  1. 包含本地文件/目录删除（`local_targets`）；
  2. 包含**任何**运行状态未知的会话（无论官方删除还是本地删除，`runtime_state == Unknown`）；
  3. 包含被当前搜索或筛选隐藏的已标记会话（`hidden_marked_count > 0`）。
- 绝不在 AGY 存在同前缀文件/记录冲突或 `.pb` 已被移除时调用 `agy conversations clean`（防止 AGY 前缀匹配误删 `<UUID>.backup.pb` 等其他文件）。
- 绝不在自定义 `AGY_HOME` / `CLAUDE_HOME` 与对应 CLI 实际目标目录不一致时调用官方 CLI 执行探测、删除、`purge` 或恢复。
- 绝不向外部 CLI 传入未校验的 `session_id`（防止以 `-` 开头导致的 CLI 参数注入及 `..`/`/` 路径穿越）。
- 绝不因 `agy conversations list` 或 `claude agents --json` 不完整解析而将未解析到的会话乐观标为 `idle` 或误判为 `orphan`。
- 绝不在启动扫描或详情预览中使用无界行读取（避免超大单行 JSONL 导致 OOM 或界面卡死）。

---

## 3. 约束条件与保证边界

- **架构约束**：继续沿用同步 + `std::thread` 并行模型，不引入 `tokio` 或新重型依赖（零新增第三方 crate）。
- **外部进程分类调用约束**（明确区分三类子进程，统一使用 `std::process::Command` 参数数组，禁止 shell 拼接）：
  1. **非交互只读/动作命令**（`agy conversations list/clean`、`claude agents/purge`、`codex delete/archive/unarchive`）：强制设置 `.stdin(Stdio::null())`、`NO_COLOR=1`（清除 `FORCE_COLOR`/`CLICOLOR_FORCE`），独立线程排空并严格分离 `stdout`/`stderr`（绝不用 `stderr` 混入 JSON/表格解析），带超时控制；
  2. **长连接 RPC 子进程**（临时 `codex app-server`）：使用 `.stdin(Stdio::piped())` 进行 JSONL RPC，独立线程排空 `stdout`/`stderr`；
  3. **交互式恢复命令**（`codex resume`、`agy --conversation`、`claude --resume`）：先暂挂 TUI，继承当前终端的 `stdin`/`stdout`/`stderr`。
- **并发与原子性保证边界**：Codex、AGY、Claude Code 外部 CLI 均不提供“原子检查非运行态并删除”的事务接口。因此 `codu` 提供的是**尽最大努力的删除前实时复核（带短 TTL 自适应重查）+ fail-closed 拦截**，而非跨进程互斥锁；极窄时间窗口内用户在另一终端同时启动同一会话的极端竞态无法由外部浏览器完全消除，并在文档中如实说明。
- **实测性能基线**：`agy conversations list --limit 0` 约 `0.24s`，`claude agents --json` 约 `0.32s`，与 Codex 发现并行执行，状态探测命令设置独立较短超时上限 `min(5s, CODU_TIMEOUT)`。

---

## 4. 方案对比与决策

| 方案 | 核心思路 | 权衡 | 结论 |
| --- | --- | --- | --- |
| **方案 1：全链路实时状态 + 搜索/预览/智能排序完整升级** | 同步并行拉取三端实时状态（Codex `app-server`、`agy conversations list`、`claude agents --json`），升级 AGY 官方删除，主表展示 `STATUS`+`DEL`，加入智能排序、多词+前缀搜索、快捷筛选、有界详情预览及恢复后刷新 | 改动覆盖 3 个 Provider + model + TUI + CLI/output，工作量中等，但并行耗时仅 ~0.3-0.5s，一次打通查找恢复与状态删除全部痛点 | **用户选定** |
| 方案 2：轻量增量版 | 仅做实时状态、AGY 官方删除、`STATUS`/`DEL` 列、智能排序与基础多词搜索；不做前缀筛选、`f` 快捷筛选、详情预览和恢复后刷新 | 改动小，但会话较多时定位目标和批量筛查可删会话仍偏弱 | 未采用 |
| 方案 3：本地瞬开 + 后台异步刷新 | 启动只扫本地磁盘瞬进 TUI，后台线程异步更新状态与排序 | 首屏最快，但需改造 TUI 为异步通道架构，且用户浏览时列表会突然跳动，复杂度高、性价比低 | 未采用 |

---

## 5. 详细设计

### 5.1 核心数据模型与基础工具（`src/models.rs` & `src/fs_util.rs`）

#### 1. 会话 ID 安全校验与有界流式行读取（`src/fs_util.rs`）

1. **`is_safe_session_id(id: &str) -> bool`**：
   - 必须非空；
   - 不得以 `-` 或 `.` 开头；
   - 不得包含任何空白字符、控制字符、NUL、`\` 或 `/`；
   - `Path::new(id).components()` 必须恰好仅包含一个 `Component::Normal(_)`。
   - 在各 Provider 发现阶段以及 `delete_session`、`delete_sessions`、`toggle_archive`、`resume_command`、`session_preview`、`TuiApp::build_resume_request` 入口强制校验。

2. **启动扫描有界行读取 `for_each_bounded_line(path, max_line_bytes, f)`**：
   - 修复现有 `codex.rs`、`agy.rs`、`claude.rs` 启动扫描中使用无界 `BufRead::read_until` 的潜在 OOM 风险；
   - 基于 `BufReader::fill_buf()` / `consume()` 逐块读取：当单行累计超过 `max_line_bytes`（默认 `512 KiB`）时，停止追加缓冲并继续流式丢弃直到遇到 `b'\n'` 或 EOF，以恒定内存跳过超大 tool-output / base64 行而不中断后续行解析。

#### 2. 统一运行状态、可删性判定与操作结果（`src/models.rs`）

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionRuntimeState {
    Running,
    Idle,
    Archived,
    Orphan,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeleteMode {
    Official,
    Local,
    BlockedRunning,
    NeedsLocalFlag,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteAssessment {
    pub mode: DeleteMode,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewMessage {
    pub role: String, // "用户" | "助手"
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionResult {
    pub ok: bool,
    pub detail: String,
    /// 删除/状态变更后若会话在本地转为新形态（如 AGY 确认 .pb 已删除但残留 brain/ 变为 Orphan），
    /// 由 Provider 返回更新后的 Session，TUI 据此原地替换而非硬编码路径探测。
    pub updated_session: Option<Session>,
}
```

`Session` 结构增量扩展（保留既有全部字段）：

```rust
pub struct Session {
    pub source: ProviderKind,
    pub updated: DateTime<Utc>,
    pub state: String,                      // 保留既有语义（codex: active/archived; agy: local/orphan; claude: active/local）
    pub status: String,                     // 保留原始运行状态字符串
    pub runtime_state: SessionRuntimeState, // 规范化运行态
    pub can_resume: bool,                   // 正常且根目录一致的会话为 true；AGY orphan 或 CLI 根目录不一致时为 false
    pub has_official_delete: bool,          // 单会话级官方删除可用性
    pub has_local_delete: bool,             // 单会话级受限本地删除可用性
    pub is_current_dir: bool,               // 预计算：是否与启动当前工作目录规范化相等
    pub session_id: String,
    pub size_bytes: Option<u64>,
    pub size_error: Option<String>,
    pub title: String,
    pub cwd: String,
    pub path: Option<PathBuf>,
}
```

`launch_cwd` 捕获规则：`let launch_cwd = std::env::current_dir().ok().map(|p| canonical_directory(&p));`（若当前工作目录不可读取，优雅退化为 `None`，所有会话 `is_current_dir = false`）。

#### 3. 方案 A 可删性判定规则（单一事实来源）

`evaluate_delete_policy(session: &Session, allow_local_delete: bool) -> DeleteAssessment`：

1. 若 `!is_safe_session_id(&session.session_id)`：
   - 返回 `DeleteMode::Unavailable`，原因 `"会话 ID 包含非法字符，拒绝删除"`，TUI 标签 `"不可删"`。
2. 若 `session.runtime_state == SessionRuntimeState::Running`：
   - 返回 `DeleteMode::BlockedRunning`，原因 `"会话正在运行，默认禁止删除"`，TUI 标签 `"禁删"`。
3. 否则若 `session.has_official_delete`：
   - 返回 `DeleteMode::Official`，原因按状态区分（`Unknown` 时注明 `"可通过官方接口删除（注意：未能确认实时运行状态，执行前需逐次确认）"`），TUI 标签 `"官方"`。
4. 否则若 `session.has_local_delete` 且 `session.path.is_some()`：
   - 若 `allow_local_delete` 为 `true`：返回 `DeleteMode::Local`，原因按状态区分（`Unknown` 时注明 `"将删除本地文件/目录，且未能确认实时运行状态"`），TUI 标签 `"本地"`。
   - 若 `allow_local_delete` 为 `false`：返回 `DeleteMode::NeedsLocalFlag`，原因按来源与状态说明（AGY orphan 提示 `"仅剩 brain/ 残留目录；如需本地清理请加 --allow-local-delete"`；Claude 提示 `"Claude Code 暂无官方单会话删除接口；可加 --allow-local-delete 本地删除，或在数据视图使用项目级 claude purge"`），TUI 标签 `"需授权"`。
5. 其余情况（例如 AGY 有 `.pb` 但找不到 `agy` 命令、`agy` 探测失败/不完整、存在同前缀冲突、或 `AGY_HOME` 与默认目录不一致、或缺少本地路径）：
   - 返回 `DeleteMode::Unavailable`，给出具体原因，TUI 标签 `"不可删"`。

#### 4. 排序与筛选模型

`filter_and_sort_sessions` 完整签名扩展接收 `quick_filter: QuickFilter` 与 `allow_local_delete: bool`：

```rust
pub fn filter_and_sort_sessions(
    sessions: &[Session],
    source_filter: Option<ProviderKind>,
    quick_filter: QuickFilter,
    query: &str,
    sort_key: SortKey,
    descending: bool,
    allow_local_delete: bool,
) -> Vec<Session>
```

- `SortKey` 扩展为 8 项，默认 `SortKey::Smart`（`session_desc = true`）：
  - `0`: `Smart`（智能排序：`is_current_dir == true` 始终排前，组内按 `updated` 排序，默认最新在前；无当前目录会话时退化为全局按 `updated` 排序）
  - `1`: `Status`（权重：`Running=4 > Idle=3 > Archived=2 > Orphan=1 > Unknown=0`，默认 `desc=true` 时 `Running` 在前；同权重组内固定 `b.updated.cmp(&a.updated)`）
  - `2`: `Delete`（权重：`Official=4 > Local=3 > NeedsLocalFlag=2 > BlockedRunning=1 > Unavailable=0`，默认 `desc=true` 时可删项在前；同权重组内固定 `b.updated.cmp(&a.updated)`）
  - `3`: `Size`（未知大小始终排末尾）
  - `4`: `Updated`
  - `5`: `Title`
  - `6`: `Cwd`
  - `7`: `Source`
- **快捷筛选（`QuickFilter`）**：
  - `All`（全部）→ `CurrentDir`（当前目录）→ `Deletable`（当前可删：`Official | Local`）→ `Running`（运行中）→ `All`。
- **增强搜索语法**：
  - 按空白切分为多个词项（`AND` 语义）。
  - 显式前缀白名单（大小写不敏感；未命中白名单的含冒号文本如 `https://...`、`C:\...` 回落为普通文本搜索）：
    - `src:<v>` / `source:<v>`：匹配来源名称（`codex`/`agy`/`claude`）
    - `status:<v>`：仅匹配规范 `runtime_state` 与原始 `status`（不匹配 Codex `state="active"`）
    - `state:<v>`：匹配 `session.state`
    - `del:<v>`：**采用显式枚举别名匹配**（禁止对中文标签做模糊子串匹配，避免 `del:可删` 误命中 `"不可删"`）：
      - 英文别名支持唯一前缀或精确匹配：`ok`/`yes` → `Official | Local`；`official` → `Official`；`local` → `Local`；`blocked`/`running` → `BlockedRunning`；`auth`/`needs_local_flag` → `NeedsLocalFlag`；`unavailable`/`no` → `Unavailable`；
      - 中文别名精确匹配：`可删` → `Official | Local`；`官方` → `Official`；`本地` → `Local`；`禁删` → `BlockedRunning`；`需授权` → `NeedsLocalFlag`；`不可删` → `Unavailable`。
    - `cwd:<v>`：同时匹配原始 `session.cwd` 与 `shorten_home(&session.cwd)`；特例 `cwd:.` 或 `cwd:here` 匹配 `session.is_current_dir == true`。
  - **防实时输入闪烁**：识别到合法前缀但 `<v>` 为空（如刚输入 `src:`）时视为恒真（no-op）。
  - 无前缀普通词项：对 `source`、`session_id`、`title`、`cwd`、`shorten_home(&cwd)`、`state`、`status`、`runtime_state` 及可删中文标签做大小写不敏感子串匹配。

---

### 5.2 Provider 升级规范

#### 1. `Provider` Trait 扩展（`src/providers/mod.rs`）

```rust
fn session_preview(&self, _session: &Session, _max_messages: usize) -> Vec<PreviewMessage> {
    Vec::new()
}

/// 批量删除入口：默认逐项调用 `delete_session`；
/// `AgyProvider` 与 `ClaudeProvider` 覆写以实现“短 TTL（2s）自适应实时复核”，
/// 既避免短批量 O(N) 子进程风暴，又避免大批量长耗时下的快照陈旧问题。
fn delete_sessions(&self, sessions: &[Session], allow_local_delete: bool) -> Vec<ActionResult> {
    sessions
        .iter()
        .map(|s| self.delete_session(s, allow_local_delete))
        .collect()
}
```

**统一有界字节窗口预览算法**：
- 启动发现阶段不调用 `session_preview`；仅在按 `Enter` 打开详情页时按需调用一次并缓存于 `Overlay::SessionDetail`。
- 打开文件前先做 `symlink_metadata` 校验（跳过符号链接与非普通文件）。
- **严禁使用无界 `BufRead::read_until` / `read_line`**：所有窗口一律使用 `file.take(window_bytes)` 读入固定上限的原始字节缓冲 `Vec<u8>`，按 `b'\n'`（`0x0A`，UTF-8 安全）切片，跳过长度 `> 256 KiB` 的单行后直接 `serde_json::from_slice`。
- **小文件单遍路径（`file_len <= 512 KiB`）**：一次读完，取第 1 条有效用户消息 + 末尾最多 `max_messages - 1` 条不重复消息（按绝对字节偏移去重）。
- **大文件双窗口路径（`file_len > 512 KiB`）**：
  - 首部窗口：从偏移 `0` 读入最多 `256 KiB`（丢弃未以 `\n` 结尾的末尾残行），提取第 1 条用户消息及其绝对字节偏移；
  - 尾部窗口：从 `file_len - 512 KiB` 读取 `512 KiB`（丢弃首条到第一个 `\n` 之前的残行），提取末尾最多 `max_messages - 1` 条消息；若因超大单行未能解析出任何消息，最多向前再退 1 个 `512 KiB` 窗口（**总读量硬上限 `1.25 MiB` = 首部 `256 KiB` + 尾部最多 `2 × 512 KiB`**）；若仍为空，则展示首部窗口解析到的消息；
  - 按绝对字节偏移去重。

#### 2. `CodexProvider`（`src/providers/codex.rs`）
- **保守状态映射（不将 `notLoaded`/`systemError` 过度解释为 `Idle`）**：
  - `status` 为 `"active"` 或以 `"active:"` 开头 → `SessionRuntimeState::Running`；
  - 否则若 `state == "archived"` → `SessionRuntimeState::Archived`；
  - 否则若来自**共享 `app-server`** 且 `status == "idle"` → `SessionRuntimeState::Idle`；
  - 其余全部归为 `SessionRuntimeState::Unknown`（包括 `notLoaded`、`systemError`、独立临时 stdio `app-server` 返回的未加载线程、本地 JSONL 回退中的 `active` 会话，以及无法识别的状态）。
  - 正常 Codex 会话：`can_resume = true`，`has_official_delete = true`，`has_local_delete = false`（`Unknown` 状态的 Codex 会话仍可通过官方接口删除，但会强制走 `ConfirmDeleteStrict`，禁用 `A` 自动确认并警示状态未知）。
- **删除保护与 TOCTOU 复核**：
  - 入口校验 `is_safe_session_id(&session.session_id)` 与 `session.runtime_state != Running`；
  - 连上共享 `app-server` socket 后、发送 `thread/delete` **之前**，先调用 `thread/read`（`{"threadId": id, "includeTurns": false}`）：若返回 `status.type == "active"` 立即中止拒绝；若服务端返回 method-not-found 则继续调用 `thread/delete`；严格保持“发出 `thread/delete` 后超时/拒绝绝不跨路径重试”的不变量。
- **归档保护**：`CodexProvider::toggle_archive` 入口校验 `is_safe_session_id` 并拒绝 `runtime_state == Running`。
- **启动扫描与预览**：本地 JSONL 回退扫描改用 `for_each_bounded_line`；详情预览采用统一有界字节窗口算法。

#### 3. `AgyProvider`（`src/providers/agy.rs`）
- **数据根目录一致性前置条件（适用于列表探测、官方删除与 `resume` 恢复）**：
  - 已复现验证 `agy` CLI 始终读写 `$HOME/.gemini/antigravity-cli`，忽略 `AGY_HOME`。
  - `is_default_root = canonical_directory(&self.root) == canonical_directory(&default_agy_root())`；
  - `cli_root_consistent = is_default_root || self.cli_enabled_for_test`（`cli_enabled_for_test` 仅通过测试构造器显式设置，绝不通过环境变量绕过）；
  - `can_use_agy_cli = self.bin.is_some() && cli_root_consistent`。
  - 当 `AGY_HOME` 指向非默认目录（`!cli_root_consistent`）时：禁止调用 `agy conversations list`、`agy conversations clean` 及 `agy --conversation` 恢复（`can_resume = false`、`has_official_delete = false`），明确提示目录与 `agy` 默认根目录不一致，避免误操作真实默认环境。
- **严格区分三态的列表解析（防不完整解析被当成健康）**：
  - 当 `can_use_agy_cli == true` 时，执行 `[agy_bin, "conversations", "list", "--limit", "0"]`（超时 `min(5s, self.timeout)`），仅解析 `stdout`（剥离 ANSI CSI）。
  - 解析结果分为三态：
    1. `EmptyValid`：退出码 0 且剥离空白后匹配精确哨兵 `"No saved conversations found."`（或匹配表头且后续 0 行非空数据）；
    2. `FullValid`：退出码 0、匹配包含 `ID`/`SIZE`/`MODIFIED`/`STATUS`/`TITLE` 的表头行，且**后续全部非空数据行 100% 成功解析**（`unparsed_lines == 0`）；每行首 token 为合法 `ID`，向后匹配**首个**空白分隔的 `YYYY-MM-DD HH:MM` 双 token 作为 `MODIFIED` 锚点，其后单 token 为 `STATUS`，剩余为 `TITLE`；
    3. `IncompleteOrFailed`：非零退出、超时、既无哨兵也无表头、或存在 `unparsed_lines > 0` → 认定探测不健康（`agy_cli_healthy = false`），记录 `fallback_note`（含未解析行数），对已解析出 `Running` 的 ID 仍保留运行态警示，其余全部退化为 `Unknown` 且 `has_official_delete = false`！
  - `STATUS` 映射：`running`/`active`/`busy`/`cancelling` → `Running`；`idle`/`paused`/`completed`/`stopped` → `Idle`；其余 → `Unknown`。
- **磁盘扫描、同前缀冲突检测与 `brain/` 合并**：
  - 磁盘 `.pb` 扫描：跳过符号链接与非普通文件；记录 `$AGY_HOME/conversations/` 下**全部** `.pb` 文件的 stem 集合（含 `*.backup.pb` 等备份文件）用于前缀冲突检测；仅将 stem 不含 `.` 且满足 `is_safe_session_id(stem)` 的 `.pb` 视为正常会话文件。
  - 若 `$AGY_HOME/brain` 不存在，视为空映射（绝不提前返回空列表）。`brain/` 解析 `transcript.jsonl` 改用 `for_each_bounded_line`。
  - **硬磁盘不变量**：只要 `$AGY_HOME/conversations/<id>.pb` 在磁盘上存在（非符号链接普通文件），绝不允许归类为 `Orphan`。
  - 对有 `.pb` 的会话：
    - 合并 `brain/<id>` 的 `cwd` 与回退标题；`updated` 优先取 `max(pb_mtime, transcript_latest_updated)`，均缺失时 DST 安全解析 `MODIFIED`；大小统计 `.pb + brain/<id>`；
    - `can_resume = cli_root_consistent`（实际恢复前再校验 `self.bin.is_some()`）；
    - `has_local_delete = false`；`path = Some(pb_path)`；
    - `has_official_delete = can_use_agy_cli && agy_cli_healthy && listed_by_agy_cli && !has_prefix_collision(id)`（只要列表或磁盘 `conversations/` 中存在其他以 `id` 为前缀的 `.pb` 记录如 `<id>.backup.pb`，直接拒绝官方删除！）。
  - 对仅存在于 `brain/<id>` 且磁盘上确无 `conversations/<id>.pb` 的目录：构造 `Orphan`（`can_resume = false`, `has_official_delete = false`, `has_local_delete = true`）。
  - 在完成 `conversations` 与 `brain/<id>` 合并拿到 `cwd` 之后，再执行 `directory: Option<&Path>` 过滤。
- **官方删除硬性三条件 + 自适应复核（彻底堵住前缀误删漏洞）**：
  - 已复现验证 `agy conversations clean --yes -- <完整UUID>` 在 `<UUID>.pb` 消失但 `<UUID>.backup.pb` 存在时会前缀命中并删除备份文件。
  - 因此对每条非 `Orphan` 删除目标，执行前必须满足以下全部条件（任一不满足即安全拒绝）：
    1. **自适应实时列表复核（fail-closed）**：在 `delete_sessions` 中维护最近一次实时列表快照及其时间戳；若尚无快照或快照已超过 `REPROBE_TTL = 2s`，重新调用 `agy conversations list --limit 0`（超时 `min(3s, self.timeout)`）。若探测结果不是 `FullValid`（或超时/失败），严格 **fail-closed** 中止删除；
    2. **精确 ID 存在且无同前缀记录**：实时列表中**必须仍包含完全相等的 `session_id`**（若已消失，立即拒绝！），且实时列表中**不存在**其他以 `session_id` 为前缀的不同 ID，同时实时状态不为 `Running`；
    3. **磁盘即时核实**：在调用 `agy conversations clean` 前一瞬，核实 `$AGY_HOME/conversations/<id>.pb` 仍是预期的非符号链接普通文件，且 `conversations/` 目录中不存在其他 stem 以 `session_id` 为前缀的 `.pb` 文件（如 `<id>.backup.pb`）；
    4. **执行后磁盘核实**：调用 `[agy_bin, "conversations", "clean", "--yes", "--", &session.session_id]` 返回成功后，**必须重新检查 `$AGY_HOME/conversations/<id>.pb` 确实已从磁盘消失**；若文件仍在，判定删除失败并报错（绝不盲目转为 `Orphan` 或从列表移除）！确认 `.pb` 已删除后，再检查 `$AGY_HOME/brain/<id>` 是否为真实非符号链接目录：若仍在，**克隆原 `session`** 仅更新 `orphan` 相关字段与重新计算的 `brain/` 大小放入 `ActionResult.updated_session`。
  - `Orphan` 目标：核实 `conversations/<id>.pb` 确实不存在，仅在 `allow_local_delete == true` 时走严格 containment 校验执行 `fs::remove_dir_all`。
- **对话预览**：校验 `is_safe_session_id` 后直接定位 `self.root.join("brain").join(&session.session_id)`，使用统一有界字节窗口算法。

#### 4. `ClaudeProvider`（`src/providers/claude.rs`）
- **数据根目录一致性前置条件（已复现验证 `claude` 认 `CLAUDE_CONFIG_DIR` 而不认 `CLAUDE_HOME`）**：
  - `effective_claude_cli_root()`：优先读取环境变量 `CLAUDE_CONFIG_DIR`（非空时展开 `~`），否则默认 `~/.claude`；
  - `ClaudeProvider::from_env()` 解析根目录顺序：`CLAUDE_HOME`（若设）→ `CLAUDE_CONFIG_DIR`（若设）→ `~/.claude`；
  - `cli_root_consistent = canonical_directory(&self.root) == canonical_directory(&effective_claude_cli_root()) || self.cli_enabled_for_test`（绝不因 `CLAUDE_BIN` 环境变量绕过根目录一致性检查）；
  - `can_use_claude_cli = self.bin.is_some() && cli_root_consistent`。
  - **统一门禁**：当 `!cli_root_consistent`（例如仅设置了指向其他目录的 `CLAUDE_HOME` 而未设置匹配的 `CLAUDE_CONFIG_DIR`）时，禁止调用 `claude agents --json`、`claude purge` 与 `claude --resume`（`can_resume = false`，并在错误提示中明确告知需设置匹配的 `CLAUDE_CONFIG_DIR`）。
- **活跃状态探测（fail-closed 排除表 + 三态解析）**：
  - 先用 `for_each_bounded_line` 扫描 `$CLAUDE_HOME/projects/*/*.jsonl`；仅当本地至少发现 1 条 `.jsonl` 会话且 `can_use_claude_cli == true` 时，才调用 `[claude_bin, "agents", "--json"]`（超时 `min(5s, self.timeout)`，独立读取 `stdout` 与 `stderr`）。
  - 严格区分三态：
    1. `EmptyValid`：退出码 0 且 `stdout` 解析为空数组 `[]` → 全部本地会话安全标为 `Idle`；
    2. `FullValid`：退出码 0、`stdout` 为 JSON 数组，且数组中**每一项**都是 JSON 对象，且**每一项非终态记录都能提取出非空字符串会话 ID**（优先 `sessionId`/`session_id`，缺失时尝试 `id`）：
       - 未显式声明终态/非活跃（`completed`/`done`/`stopped`/`exited`/`failed`/`cancelled`/`canceled`/`terminated`/`killed` 或 `running == false`/`active == false`）→ 标为 `Running`（单调合并，绝不被覆盖）；
       - 未命中活跃列表的本地 `.jsonl` 会话 → 标为 `Idle`；
    3. `IncompleteOrFailed`：非零退出、超时、非法 JSON / 非数组、或数组中存在非对象/无法提取 ID 的非终态活跃记录 → 已提取出 ID 的活跃项标为 `Running`，**其余所有未命中会话一律保守标为 `Unknown`** + 记录 `fallback_note`（绝不将不完整解析当成“确认空闲”！）。
  - 所有 Claude 会话：`can_resume = cli_root_consistent`、`has_official_delete = false`、`has_local_delete = true`。
- **单会话删除保护与自适应 TOCTOU 复核**：
  - 入口校验 `is_safe_session_id`、`session.runtime_state != Running` 与 `allow_local_delete == true`；
  - `delete_sessions` 覆写：当 `can_use_claude_cli == true` 时，使用 `REPROBE_TTL = 2s` 自适应刷新 `claude agents --json`：
    - 命中 `Running` → 立即拒绝删除；
    - 复核为 `IncompleteOrFailed`：对 `session.runtime_state != Unknown` 的目标执行 **fail-closed** 中止并报错；对 `session.runtime_state == Unknown` 的目标（TUI 已通过独立的未知状态警告让用户显式逐次确认）允许继续受限本地删除；
  - 沿用严格 containment 校验执行 `fs::remove_file`。
- **项目级 `purge_project` 的 Provider 层双重护栏**：
  - **护栏 1（根目录一致性，无论 `dry_run` 真假）**：若 `!cli_root_consistent`，直接拒绝并返回 `"当前浏览的数据目录与 Claude CLI 配置目录不一致；请设置匹配的 CLAUDE_CONFIG_DIR 后再执行 purge"`；
  - **护栏 2（实时运行态拦截，`!dry_run` 且 `can_use_claude_cli == true`）**：执行一次实时 `claude agents --json`（严格 **fail-closed**：`IncompleteOrFailed` 即拒绝执行 `--yes`），同时比对活跃 agent 的规范化 `cwd` 与该项目目录下 `.jsonl` 提取出的 `session_id`，任一命中即拒绝 `purge`。
- **对话预览**：对 `session.path` 采用统一有界字节窗口读取。

---

### 5.3 TUI 交互与界面（`src/tui.rs` & `src/fs_util.rs`）

#### 1. 构造参数与纯状态机 pending 队列
- `TuiApp::new` 与 `run_tui` 传入：`directory_filter: Option<PathBuf>`、`launch_cwd: Option<PathBuf>`、`initial_query: String`。
- 保持 `TuiApp::handle_key` 完全纯净可测，阻塞 I/O 通过 `pending_resume: Option<ResumeRequest>`（含 `source` 与 `session_id`）和 `pending_refresh: Option<RefreshTarget>`（`All | Single(ProviderKind)`）交由 `run_tui` 先渲染状态帧再执行。

#### 2. 主列表布局、响应式列宽、隐藏标记提示与色彩
```text
 codu │ [会话] [数据]                                           [允许本地删除]
 codex:20 agy:12 claude:10 │ 当前目录:3 │ 已选:3(含隐藏:2) │ 排序:smart↓  120.5M
  SRC    STATUS   DEL    SIZE UPDATED          NAME / INTRO                 CWD
> agy    running  禁删    14M 2026-12-14 16:05 @ 查看文档和代码，汇报现状…  ~/projects/.../codu
  claude idle     需授权  2.1M 2026-12-14 14:20 @ 修复 purge 预览输出       ~/projects/.../codu
  codex  idle     官方    8.4M 2026-12-13 21:10   重构 Rust TUI 状态机      ~/projects/.../codu
  agy    orphan   需授权  32M  2026-12-10 09:00   旧任务残留 brain 目录     ~/projects/other
 / 搜索(空格多词/src:/status:/del:)  f 筛选  s 源  0-7 排序  r 恢复  d 删除  Ctrl+R 刷新
```

- **宽字符对齐安全**：当前目录标记使用纯 ASCII `@ `（着色青色/黄色）。
- **隐藏标记显式告警**：上下文栏统计 `hidden_marked_count`（`self.marked` 中不在当前 `visible_sessions` 里的数量），当 `hidden_marked_count > 0` 时醒目显示 `已选:N(含隐藏:M)`。
- **响应式列宽**：`>= 96` 完整 16 列 `UPDATED`（`YYYY-MM-DD HH:MM`）；`76..96`（含标准 80 列）紧凑为 11 列 `UPDATED`（`MM-DD HH:MM`）保住 `CWD`；`< 76` 隐藏 `CWD`；`< 64` 同时隐藏 `UPDATED` 保底 `NAME / INTRO`。未知大小在上下文栏紧凑显示为 `12.0M (+2?)`；每帧仅计算一次 `visible_sessions()`。

#### 3. 快捷键、弹窗与确认规则（彻底消除风险盲区）
- **修饰键隔离**：`handle_sessions_key` 与 `handle_search_key` 匹配 `KeyCode::Char(_)` 时排除 `KeyModifiers::CONTROL`；顶层 `handle_key` 响应 `Ctrl+R`（会话视图设 `pending_refresh = Some(RefreshTarget::All)`；数据视图调用 `refresh_data_view()`）。
- **排序 / 筛选 / `Esc`**：`0` 切回 `smart`；`1-7` 对应 `STATUS`/`DEL`/`SIZE`/`UPDATED`/`TITLE`/`CWD`/`SRC`；`f` 循环切换 `QuickFilter`；`Esc` 优先清搜索词，已空则重置 `quick_filter` 与 `source_filter` 并归零光标和滚动偏移。
- **详情弹窗（`Enter` / `l` / `→`）**：
  - 尺寸 `88% × 84%`，内部垂直 `Layout` 拆分正文区与底部固定 1 行操作栏（`r 恢复  d 删除  Esc/q/h 返回`），80×24 永不裁切；
  - 打开时懒加载并缓存 `preview`；
  - 弹窗内 `r` 关闭弹窗并恢复该单条会话；弹窗内 `d` 关闭弹窗并**仅以该单条会话**调用 `trigger_delete_targets(vec![session], 0)`（绝不触发 `self.marked`）。
- **删除确认分层（三项高风险条件相互独立判定）**：
  - 主列表按 `d` 时计算 `targets = action_targets(&visible)` 与 `hidden_marked_count`（`targets` 中不在当前 `visible` 里的数量）。
  - 将 `targets` 拆分为 `official_targets`、`local_targets` 及分类跳过计数（`skipped_running`、`skipped_needs_local`、`skipped_unavailable`）；
  - 独立统计三项高风险标志：
    1. `has_local = !local_targets.is_empty()`；
    2. `unknown_count = executable_targets.iter().filter(|s| s.runtime_state == Unknown).count()`（**同时覆盖官方删除和本地删除中的 `Unknown` 会话**！）；
    3. `hidden_count = hidden_marked_count`（仅统计可执行目标中被隐藏的数量，或全部隐藏标记数并明确展示）。
  - **放行 `A` 自动确认的唯一条件**：`!has_local && unknown_count == 0 && hidden_count == 0`（全部为当前可见、已核实非运行态的官方删除目标），此时走 `Overlay::ConfirmDeleteOfficial`（支持 `[y/N/A]`）。
  - **其余任意情况**（含本地删除 **OR** 含任何 `Unknown` 运行态会话 **OR** 含隐藏已标记会话）：强制忽略 `delete_confirm_all`、禁用 `A`，弹出 `Overlay::ConfirmDeleteStrict`，**逐项独立叠加展示对应警示**：
    - `has_local` → 展示 `"⚠ 含本地文件/目录删除，可能遗留外部索引引用"`；
    - `unknown_count > 0` → 展示 `"⚠ 含 {unknown_count} 个运行状态未知会话，未能确认是否正在运行"`；
    - `hidden_count > 0` → 展示 `"⚠ 含 {hidden_count} 个被当前搜索/筛选隐藏的已标记会话"`；
    - 并展示待删目标摘要预览（前 3–5 条的 `source / status / title / cwd` + `…等共 K 个`），让用户在按下 `y` 前看清真实删除范围。
  - `execute_deletes` 按来源分组调用 `provider.delete_sessions(...)`；所有 `ok == true` 的 key 一律移出 `self.marked`；`updated_session == Some(u)` 原地替换并计入 `transitioned_to_orphan` 在状态栏清晰汇报。
- **归档（`a`）**：跳过不支持归档的来源与 `Running` 会话并分类汇报；若存在隐藏标记项，在状态栏显式注明本次包含隐藏标记数；成功后同步更新 `item.state` 与 `item.runtime_state`。
- **恢复（`r`）与刷新**：`build_resume_request` 校验 `session.can_resume` 与 `is_safe_session_id`；外部恢复进程退出后自动设 `pending_refresh = Some(RefreshTarget::Single(req.source))`，复用 `directory_filter`、重算 `is_current_dir`、清理孤立 `marked` 并按 `(req.source, req.session_id)` 重新定位光标。
- **数据视图联动**：AGY `conversations/` 与 `brain/` 均标为 `action = "会话"`；跳转会话视图时重置 `quick_filter = QuickFilter::All` 并清空冲突搜索词；Claude 项目 `purge` 复用 `ClaudeProvider::purge_project` 的根目录一致性与实时运行态双重护栏。

---

### 5.4 CLI 与非交互输出（`src/cli.rs` & `src/output.rs` & `src/main.rs`）

- 新增可选参数 `-q, --query <QUERY>`：
  - 交互模式：预填会话视图 `session_query`；
  - `--plain` / `--json` 模式：复用 `filter_and_sort_sessions`（`QuickFilter::All`、`SortKey::Smart`、`descending = true`、`cli.allow_local_delete`）。
- **显式声明的 `v0.4.0` 非交互输出变更（待用户确认）**：
  1. `--plain` TSV 保持第 1–8 列位置不变，第 9 列追加 `DELETABLE`（`SOURCE\tSTATE\tSTATUS\tUPDATED\tSESSION_ID\tSIZE\tNAME / INTRO\tCWD\tDELETABLE`）；
  2. `--plain` 第 3 列 `STATUS` 由原始 provider 状态调整为规范化 `runtime_state`（`running`/`idle`/`archived`/`orphan`/`unknown`）以与 TUI 主表一致，原始 `status` 仍完整保留在 `--json` 的 `status` 字段中；
  3. `--plain` 与 `--json` 默认同步采用智能排序（当前目录有会话时置顶，否则按时间倒序），与 TUI 视图顺序一致（因为 `v0.4.0` 尚未发布，当前在 `dev` 分支统一口径）。
- `--json` 保留既有全部字段，增量新增 `runtime_state`、`can_resume`、`deletable`、`delete_mode`、`delete_reason`、`is_current_dir`。
- `write_tsv` 与 `write_json` 扩展接收 `allow_local_delete: bool`。

---

## 6. 测试与既有夹具影响清单

1. **P0 安全回归测试**：
   - AGY 前缀冲突防护：存在 `<UUID>.backup.pb` 时，即使 `<UUID>.pb` 存在或已消失，均拒绝调用 `agy conversations clean`；删除后 `.pb` 未消失时返回失败且不转 `Orphan`；
   - 数据目录一致性防护：自定义 `AGY_HOME` 拒绝 `list`/`clean`/`resume`；仅设 `CLAUDE_HOME` 未设匹配 `CLAUDE_CONFIG_DIR` 时拒绝 `agents`/`purge`/`resume`，设置匹配 `CLAUDE_CONFIG_DIR` 时正常放行；
   - `is_safe_session_id` 拒绝 `-` 开头、`..`、`/`、空白、空串；`agy conversations clean --yes -- <id>` 参数数组断言。
2. **P1 状态、复核与弹窗安全测试**：
   - Codex `notLoaded` / `systemError` 及临时 stdio app-server 均映射为 `Unknown`（不误标为 `Idle`，禁用 `A`）；`active` 映射为 `Running`（禁删且禁归档）；
   - AGY/Claude 不完整解析（部分数据行解析失败 / 活跃 JSON 对象缺 ID）一律降级为 `Unknown` 且不判为空闲；
   - 批量删除自适应 TTL 复核（超过 2s 自动重查）与 AGY/Claude fail-closed 拦截；
   - Claude `Unknown` 本地删除在 `ConfirmDeleteStrict` 中**同时**展示本地删除警告与未知运行态警告；
   - 隐藏已标记会话（在项目 A 标记、搜索项目 B 后按 `d`）强制禁用 `A` 并弹出含隐藏标记警示和目标预览的确认框。
3. **有界读取与预览测试**：
   - `for_each_bounded_line` 启动扫描超长单行（>1 MiB）恒定内存跳过且继续解析后续行；
   - 有界字节窗口预览（总读量上限 1.25 MiB）验证多字节中文跨边界 seek、去重、尾部巨行回退不空白、AGY 读取 `brain/<id>`。
4. **TUI 状态机与搜索测试**：
   - 智能排序（含 `current_dir()` 失败与 `o` 反转）、`SortKey::Status`/`Delete` 默认降序极性；
   - `del:可删` 精确匹配不误命中 `不可删`，`cwd:~/...` 匹配，空前缀防闪烁，`status:active` 不误命中 Codex 空闲会话；
   - `SessionDetail` 内按 `d` 仅删当前会话、80×24 底部操作栏不裁切、`Ctrl+R` 不冲突 `r`/搜索且走 `pending_refresh`。
5. **既有夹具同步**：
   - `src/providers/codex.rs`：`test_codex_shared_websocket_lists_and_deletes_without_retry` 区分测试 `idle` 删除成功与 `active` 禁删；
   - `src/providers/agy.rs` 与 `tests/cli_integration.rs`：区分正常 `.pb + brain` 会话与纯 `brain` 孤儿会话；
   - `src/output.rs`：更新验证第 9 列 `DELETABLE` 与新增 JSON 字段。

---

## 7. 留给实现者决定的细节（What's Left to the Builder）

- 详情弹窗内预览区域与待删目标摘要随终端高度自适应的行数裁剪与单条截断长度。
- 数据视图 `AgyProvider::DATA_DESCRIPTIONS` 中 `conversations/` 与 `brain/` 的说明文案同步更新。
- README / README.en.md 的同步更新及 `Cargo.toml` 版本/Homebrew 同步留待后续正式发版时按仓库约定处理。
