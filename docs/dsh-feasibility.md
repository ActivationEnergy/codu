# DeepSeek Harness（DSH）接入评估

[阅读首版产品与工程设计](superpowers/specs/2026-12-15-dsh-session-design.md) · [体验虚构数据交互原型](prototypes/dsh.html)

**建议先接入只读会话浏览。** 本机验证表明，即使不启动 Web 服务、不发送模型请求，也能从会话日志头取得 ID 和工作目录，结合缓存显示大部分标题。交互式恢复、活跃状态和写操作还需要分别验证。

评估日期为 2026-12-15，样本来自 macOS 上的 `@deepseek-ai/dsh 0.2.2-rc.1`。评估基线为 v0.4.0。**v0.5.0 已提供显式启用的只读浏览、开场预览和 ID 定位**，执行 `codu --source dsh` 即可使用。下文保留接入前的观察和取舍，当前行为见[功能矩阵](capabilities.md)和[开发验收记录](superpowers/plans/2026-12-15-dsh-v0.5.0.md)。

## 目前能支持到什么程度

| 用户需求 | 可行性 | 证据和限制 |
| --- | --- | --- |
| 列表、会话 ID、工作目录、项目过滤 | 已验证数据可读 | 读取最高版本的规范日志头，使用实际 ID 和 cwd，不能从目录名倒推。 |
| 按当前目录优先、搜索标题与 ID、JSON / TSV 导出 | 建议首版复用 | 可沿用 codu 的筛选、排序与导出。标题缓存缺失时展示 ID。 |
| 磁盘大小、数据目录浏览 | 建议首版只读 | 会话目录可能同时包含新旧日志。磁盘统计包含实际占用，逻辑会话只列一条。 |
| 更新时间 | 可提供估算 | 创建时间不等于最后活动时间。日志修改时间只能作为近似值，迁移也会改写时间。 |
| 最近对话预览 | 有条件可行 | 默认日志为 Zstandard 压缩的事件流，不能直接复用未压缩 JSONL 的尾部字节窗口。需单独验证事件语义和读量上限。 |
| 按 `r` 进入指定会话 | 本机未证实 | 本机缺少 TUI 配置，Web 帮助中未找到指定会话的启动参数。一次性续跑会执行任务。 |
| 运行状态、归档状态 | 尚无可靠的统一判据 | 文件锁只涉及写入所有权。存档涉及工作区状态。需要验证具备访问权限的运行时接口及离线降级规则。 |
| 删除、批量删除、归档和取消归档 | 首版不开放 | 尚未验证可精确定位目标、保护活跃会话、维护关联数据并核验结果的完整操作路径。 |

## 证据一 · 启动器和具体应用分开验证

DSH 顶层命令根据 profile 启动不同应用。顶层帮助列出了 `tui --resume` 示例，[官方 CLI 说明](https://github.com/deepseek-ai/deepseek-harness/blob/master/apps/cli/README.zh.md)明确该示例依赖已安装的 TUI 配置。不能只用顶层帮助判断用户机器上的恢复能力。

使用独立临时 `HOME` 和 `DSH_HOME` 检查随包提供的默认配置，避免修改现有配置。结果如下。

| 只读检查 | 本机观察 | 对 codu 的含义 |
| --- | --- | --- |
| `dsh --version` | `0.2.2-rc.1` | 结论限定到该版本和已检查的配置。 |
| `dsh tui --help` | 退出码 1，提示不存在该 profile | 不应默认生成 `dsh tui --resume <id>`。用户另装的 profile 需要单独检测。 |
| `dsh web --help` | 可配置地址、端口和是否打开浏览器 | 启动 Web 界面不能证明可直接进入目标会话。 |
| `dsh headless --help` | 支持 `--session-id`，任务从参数或标准输入取得 | [Headless 文档](https://github.com/deepseek-ai/deepseek-harness/blob/master/packages/bundle/headless/README.zh.md)描述的是带历史执行一次任务。不能用自动发送“继续”等消息模拟打开会话。 |

## 证据二 · 本地日志与缓存

在本机默认数据根目录下只读检查文件布局。对每个会话目录按数字选择最高代日志，仅读取有上限的首个压缩帧，检查头字段和缓存身份。以下为汇总，未收录用户路径、会话 ID、标题、正文或凭据。

| 样本观察 | 结论 |
| --- | --- |
| 28 个项目目录、107 个会话目录，合计 108 份压缩日志 | 同一会话可以同时保留两代日志。按文件计数会重复。 |
| 107 份 `session.v4.jsonl.zstd`，另有 1 份旧 `session.jsonl.zstd` | 本机样本以 v4 为主。不能假设所有安装都使用同一格式。 |
| 107 个不同的 ID，107 份头部均有 `cwd` 和 `createdAt` | 核心列表可由日志头生成。没有从头部取得标题或最后更新时间。 |
| 107 份逐会话缓存的文件标识、工作目录、创建时间与日志头吻合，其中 104 份有非空标题 | 标题覆盖约 97%，仅代表这批样本。缺失或不匹配时回退到 ID。 |
| 只有 2 份缓存包含有效的 `lastPromptAt` | 不能依赖缓存完整还原最近活动时间。 |
| 107 个会话目录均有 `session.lock` | 仅凭锁文件存在无法判断正在运行。 |

[官方 JSONL 持久化说明](https://github.com/deepseek-ai/deepseek-harness/blob/master/packages/session/session-persistence-jsonl/README.zh.md)说明了按代选择日志、可选压缩、文件头和写锁的含义。默认样本路径为 `$DSH_HOME/sessions/<项目>/<会话>/`，但具体后端和存储根可由配置改变。遇到未支持的更高版本，不应静默改读旧版本并冒充当前记录。

[官方投影缓存说明](https://github.com/deepseek-ai/deepseek-harness/blob/master/packages/session/session-projection-cache/README.zh.md)将日志作为权威来源。缓存可能滞后，`storages/session_projcache/` 下的记录只能补充展示信息。工作区成员、归档和活跃状态还涉及其他服务，详见[会话控制器说明](https://github.com/deepseek-ai/deepseek-harness/blob/master/packages/api/session-controller/README.zh.md)。这些链接指向上游主分支，升级后应重新核对本机版本。

## 建议的首版范围与验收

1. 在 [Provider 接口](../src/providers/mod.rs#L30) 上新增只读实现，明确注册[来源类型](../src/models.rs#L12)、[构造入口](../src/main.rs#L16)和[默认来源列表](../src/providers/mod.rs#L354)。首轮可仅在显式选中 DSH 时启用，便于评估启动成本。
2. 以日志头生成清单，按 ID 去重。仅在 ID、工作目录和创建时间一致时取缓存标题。展示大小和时间的估算依据。对超限、损坏、未知版本、符号链接和自定义根目录使用隔离夹具验证。
3. 没有独立证据时返回 `runtime_state=unknown`、`can_resume=false`、`delete_mode=unavailable`。即使传入 `--allow-local-delete`，也不能删除 DSH 文件。混合选择多来源时明确跳过 DSH。
4. 扫描前后核对源目录没有变化，不加载凭据、不触发格式迁移、不启动模型任务。验证历史日志共存时只有一行，缺失标题时仍能用 ID 查找，缺失 DSH 时不影响其他三个来源。

本机已安装的 DSH 工作区组件和[官方工作区说明](https://github.com/deepseek-ai/deepseek-harness/blob/master/packages/client/ui-workspace/README.zh.md)均支持在侧栏按会话 ID 搜索。首版可提供完整 ID 供用户粘贴查找。直接打开仍需验证同一 ID、没有新增提示词、没有触发模型任务，满足这些条件才适合接入 codu 的 `r` 键。
