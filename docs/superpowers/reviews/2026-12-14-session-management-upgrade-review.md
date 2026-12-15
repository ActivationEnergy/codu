# codu 会话管理升级｜架构与代码对抗式审查

> 这是基线版本的审查记录。2026-12-15 的修复结果和两轮验收见[修复方案与验收记录](../plans/2026-12-14-session-management-fixes.md)。

**基线结论为暂缓合并和发布。** 项目清理可能选错目录，AGY 正常列表被判为异常，删除前状态变化和 Claude 后台会话识别也有缺口。建议先修复 R1–R4，再按本文的验收条件复测。保留同步并行扫描和现有 Provider 分层。

| 审查范围 | 记录 |
| --- | --- |
| 日期与版本 | 2026-12-14，`dev`，Rust `0.4.0` 开发版 |
| 对比范围 | `733d5c5..caacc48`，共 10 个提交 |
| 审查快照 | `caacc480cf92e1dda1e1198159b32e68527bf8f7` |
| 设计与计划 | [设计合并稿](../specs/2026-12-14-session-management-upgrade-design.md) · [实施计划](../plans/2026-12-14-session-management-upgrade.md) |
| 验证环境 | macOS，AGY 1.5.30，Claude Code 2.1.326，Codex CLI 0.177.4 |

本文合并两轮代码审查和两轮报告复审的最终结论。代码链接的行号对应上述快照。实验使用隔离目录、模拟服务和伪终端。真实清理命令只执行预览，涉及正式删除的请求由模拟服务接收，未删除真实用户会话。

## 合并前应解决的四项问题

| 编号 | 级别 | 用户影响 | 证据边界 |
| --- | --- | --- | --- |
| R1 | P0 | 选中 Claude 项目 B，却准备清理项目 A | TUI 和真实 CLI 预览均已验证，正式命令只记录参数 |
| R2 | P1 | 本机 AGY 的空闲会话显示为未知，官方删除不可用 | 真实 CLI 输出、对照实验及 Debug、Release 构建均已验证 |
| R3 | P1 | 删除前状态变为未知，仍沿用此前的自动确认 | 模拟 Codex 和 AGY 服务收到删除请求 |
| R4 | P1 | Claude 仍存活的后台会话可能被标为空闲，短 ID 可能匹配不到本地会话 | 官方字段定义和模拟记录验证，未对真实活跃会话执行删除 |

### R1 · Claude 清理目标与选中目录不一致

在同一父目录下创建两个合法目录。A 名为 `repo`，B 名为 `repo `（最后一个字符是空格）。为两个项目分别建立有独立 UUID 的会话记录。Claude 的真实 `purge --dry-run` 能区分两者，项目数据目录分别以 `-repo` 和 `-repo-` 结尾。

| 操作 | 观察结果 |
| --- | --- |
| 以 A 为 `DIRECTORY` 过滤 | 同时返回 A 和 B |
| 以 B 为 `DIRECTORY` 过滤 | 未返回任何会话 |
| 在数据视图筛选并选中 B，按 `d` | 弹出确认框，官方预览指向 A |
| 按 `n` 取消 | 仅调用预览，未发出正式清理命令 |
| 再次选中 B 并按 `d`、`y` | 模拟 CLI 收到指向 A 的 `purge --yes` |

**原因。** [会话读取](../../../src/providers/claude.rs#L186)使用[展示文本清洗函数](../../../src/fs_util.rs#L426)处理工作目录。[清理目标解析](../../../src/providers/claude.rs#L245)和[执行入口](../../../src/providers/claude.rs#L1499)还会去掉路径首尾空白。[TUI](../../../src/tui.rs#L1606)保留了选中的项目数据目录，但 Provider 只收到处理后的工作目录。两条路径由此合并。确认框可以取消操作，却无法恢复已经丢失的路径信息。

基线 `733d5c5` 已在清理路径上使用 `trim()`。这是历史遗留风险。此次新增的数据根目录一致性检查解决了跨配置目录的问题，同一根目录内仍然可能选错项目。

**验收条件**

- [ ] 过滤、恢复和清理保留原始路径身份。展示所需的缩写和清洗不改变操作参数。
- [ ] A、B 各自只匹配自己的会话。清理预览和执行均对应选中的项目数据目录。
- [ ] 无法验证目录对应关系时拒绝清理并说明原因。取消确认后不得发出正式请求。

### R2 · AGY 把官方汇总行计为解析错误

本机 `agy conversations list --limit 0` 的非空输出在表头前包含一行统计信息。以下为隔离目录中的简化样本。

```text
Saved conversations: 1 (total 0 B)

ID                                    SIZE  MODIFIED          STATUS  TITLE
12345678-1234-4321-8234-123456789012  0 B   2026-12-14 10:01  idle    (untitled)
```

[解析器](../../../src/providers/agy.rs#L569)将表头前的非空行计入 `unparsed_lines`。[发现逻辑](../../../src/providers/agy.rs#L1346)随后保留已识别的运行中警示，将其余状态降为 `Unknown`，禁用官方删除。本机真实列表也包含同样的汇总行。

| 只改变列表输入 | `runtime_state` | `delete_mode` |
| --- | --- | --- |
| 官方原始输出，分别含 1 条和 2 条空闲会话 | `unknown` | `unavailable` |
| 仅移除汇总行，其他内容不变 | `idle` | `official` |
| 移除汇总行后再加入一条异常数据行 | `unknown` | `unavailable` |

**验收条件**

- [ ] 识别已知官方汇总格式，使用保留汇总行的真实输出作为测试夹具，覆盖空列表、单条和多条记录。
- [ ] 正常空闲会话能被 `status:idle`、`del:official` 找到。未知格式或损坏数据仍触发安全降级。
- [ ] 删除前仍要求精确 ID、目标普通文件存在且无同前缀记录。执行成功后仍需检查主文件确实消失。

### R3 · 删除前状态变为未知，自动确认仍然有效

在 TUI 已启用 `A` 的条件下，列表初始状态为 `idle`。随后只改变删除前复核返回的状态。

| 复核响应 | 模拟服务观察到的结果 |
| --- | --- |
| Codex `thread/read` 返回 `notLoaded` | 未再次弹窗，随后收到 `thread/delete` |
| AGY 返回无法识别的状态值 | 未再次弹窗，随后收到 `conversations clean --yes` |
| 复核明确返回运行中 | 删除被拦截 |

[TUI 确认分级](../../../src/tui.rs#L1145)依赖列表快照。[Codex 发现阶段](../../../src/providers/codex.rs#L611)已将 `notLoaded` 归为未知，但[删除前检查](../../../src/providers/codex.rs#L1324)和 [AGY 复核](../../../src/providers/agy.rs#L1058)只拦截明确运行中的状态。AGY 实验使用解析器可接受的列表格式，隔离了 R2 的影响。

[OpenAI App Server 文档](https://learn.chatgpt.com/docs/app-server)说明 `thread/read` 不会将线程加载到内存。实验确认了未知状态警告被跳过，未证明真实运行中的会话已被删除。

**验收条件**

- [ ] 复核明确为运行中时拒绝。若已知状态变为未知，停止该目标的删除，提示刷新并重新确认。
- [ ] 原本就是未知状态的目标仍须经过明确的风险提示，不允许 `A` 跳过。
- [ ] 测试断言服务端未收到未经确认的删除请求。保留 Codex 发出删除请求后不跨路径重试的约束。

### R4 · Claude 的任务状态和会话身份被混用

[Claude Agent View 官方说明](https://code.claude.com/docs/en/agent-view)区分了任务进度、进程存活和会话身份。后台会话的 `state=done` 表示上一轮工作结束，进程可能仍然存活。`sessionId` 是会话 UUID，`id` 是后台任务短 ID。

[非活跃判定](../../../src/providers/claude.rs#L661)会直接排除 `done` 记录，后续也就失去了该记录的工作目录和 ID。[身份提取](../../../src/providers/claude.rs#L690)则在完整会话 ID 缺失时接受短 ID，可能把无法关联的记录当成已完整识别。

以下结果来自按官方字段构造的样本，使用 Release 二进制并开启 `--allow-local-delete`。其中 `local` 表示进入本地删除候选，仍需用户确认。

| 模拟输入 | 当前结果 |
| --- | --- |
| 后台 `working`、`busy`，带完整 UUID | `running / blocked_running`，项目清理被拦截 |
| 交互式 `idle`，带完整 UUID 和 PID | `running / blocked_running` |
| 后台 `done`、`idle`，带完整 UUID 和 PID | `idle / local`，项目清理确认后模拟 CLI 收到正式请求 |
| 后台 `working`、`busy`，只有短 ID | 同目录的本地 UUID 会话被判为 `idle / local`，证据不足以确认两者是否为同一会话 |
| 活跃记录缺少全部 ID | `unknown / local`，有探测不完整提示 |

此问题涉及[设计中的排除规则](../specs/2026-12-14-session-management-upgrade-design.md#L318)，需同步修正设计假设。复审没有取得真实存活后台会话的对应样本。

**验收条件**

- [ ] 对带有存活证据且 UUID 匹配的会话，不因 `done` 放开单会话删除或项目清理。
- [ ] 不将后台短 ID 当作会话 UUID。无法可靠关联时，相关会话不得直接标为空闲，项目级清理按探测不完整处理。
- [ ] 保留正常交互式空闲等待、后台工作中、合法空列表及不完整记录的对照测试。

## 两轮报告复审后调整的判断

第一轮复审检查证据能否支撑结论，第二轮复审检查风险等级和整改范围。下表取代初审中相应的定性。

| 事项 | 最终判断 | 依据与处理 |
| --- | --- | --- |
| Claude 不同工作目录的子代理 | 撤销 P1，待证实 | [项目 ID 收集逻辑](../../../src/providers/claude.rs#L501)确实会过滤不同工作目录的记录，但原实验假设子代理会以独立会话身份出现在活跃列表。[子代理文档](https://code.claude.com/docs/en/sub-agents)和 [Agent View 文档](https://code.claude.com/docs/en/agent-view)未证实该假设。保留模拟用例，不扩大扫描范围。 |
| stdout 未收到 EOF | P3，防御性改进 | 子进程持有管道时，父进程可能已输出完整的 `[]`。[管道收集器](../../../src/providers/mod.rs#L155)未收到 EOF 不足以证明数据丢失。保留对超限截断和非法结构的拒绝。 |
| `can_resume` 与 `deletable` | 产品语义待定 | 无 Codex 命令且无共享服务时，本地记录仍可返回两个 `true`。符合[当前设计](../specs/2026-12-14-session-management-upgrade-design.md#L269)，需区分会话支持的动作与当前环境可执行的动作。 |
| 批量复核过期测试 | P2，测试缺口 | 实现会在快照过期后重查。临时副本取消 AGY 过期重查后，原有 88 个测试仍全部通过。 |
| 大文件与渲染性能 | 暂缓重构 | 文件行数包含测试。空闲轮询和列表复制在基线中已经存在，当前渲染已复用每帧的可见列表。先测量实际开销。 |

### 批量复核的补充实验

使用两个模拟 AGY 会话。在第一条清理请求后，将后续探测的状态改为运行中。模拟清理命令返回失败，避免删除文件。下表包含启动时的首次列表查询。

| 第一条请求耗时 | 调用顺序 | 结果 |
| --- | --- | --- |
| 0.05 秒 | `list → list → clean → clean` | 2 秒内复用快照 |
| 2.25 秒 | `list → list → clean → list` | 快照过期后重查，未发出第二条清理请求 |

建议将第二条路径补成回归测试，断言第二次清理请求没有发生。当前实现符合[设计声明的并发边界](../specs/2026-12-14-session-management-upgrade-design.md#L74)。短时间内的并发状态变化仍可能发生，无需为此增加跨进程锁、后台服务或持久化表。

## 已核实的原有保护

- [AGY 删除](../../../src/providers/agy.rs#L1049)已检查精确 ID、列表与磁盘前缀冲突并核验删除结果，覆盖原先误匹配同前缀备份的场景。
- [Claude 根目录校验](../../../src/providers/claude.rs#L884)已处理 `CLAUDE_HOME` 与 `CLAUDE_CONFIG_DIR` 不一致的问题，R1 涉及同一数据根目录内的不同项目。
- [严格确认](../../../src/tui.rs#L1145)独立统计本地删除、未知状态和筛选隐藏的目标，任一风险均禁用自动确认。R3 涉及弹窗决策之后的状态变化。
- 三个来源的本地 JSONL 扫描已使用[有界逐行读取](../../../src/fs_util.rs#L632)。[详情预览](../../../src/fs_util.rs#L744)读取上限为 1.25 MiB。[中文删除筛选](../../../src/models.rs#L446)已区分“可删”和“不可删”。
- 非交互命令、Codex stdio RPC 和交互式恢复使用各自适用的标准输入方式。

## 验证记录与发布边界

| 审查快照上的检查 | 结果 |
| --- | --- |
| `cargo test --locked --offline --quiet` | 86 个单元测试、2 个集成测试通过 |
| `cargo clippy --offline --locked --all-targets --message-format short -- -D warnings` | 通过 |
| `cargo build --release --offline --locked` | 通过 |
| `git diff --check 733d5c5..caacc48` | 通过 |
| `cargo fmt --all -- --check` | 未通过，存在格式差异 |

建议在修复 R1–R4 时补齐真实协议夹具、过期复核和错误目标的回归测试。架构调整限于路径身份、状态解释和执行前风险检查。现有证据不支持整体重写 TUI 或 Provider。

**发版前另行处理。** [中文 README](../../../README.md)、[英文 README](../../../README.en.md) 和 [CLI 帮助](../../../src/cli.rs#L10)应说明智能排序、删除条件及 TSV 第三列语义与新增第九列。[发布工作流](../../../.github/workflows/release.yml#L29)仍读取仓库中已不存在的 `codu.py` 并执行 Python 打包，基线已存在该问题。正式发布 Rust 版本前需迁移并验证工作流，再同步 Homebrew Formula。本次仅记录审查结论，未改变安装产物或元数据，无需更新指向 `v0.3.6` 的 tap。
