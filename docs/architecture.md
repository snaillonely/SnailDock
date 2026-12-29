# 系统架构

SnailDock 采用 `App + muxd` 双常驻进程架构。每个数据目录在常态下只保留一个原生 GPUI `App` 进程和一个精简独立的终端守护进程 `muxd`。应用升级或重启期间，终端伪终端（PTY）与正在执行的 Agent 任务保持在 `muxd` 中持续运行。

## 进程与职责

| 组件 | 持有的状态与职责 | 代码入口 |
| --- | --- | --- |
| App (`snaildock`) | 原生 AppKit 窗口、焦点、输入法、GPUI 视图与 Metal 渲染、工作区与存储独占写入、Hook 与 CTL 服务、本地媒体预览服务以及无感热更新协调 | [应用宿主](../apps/snaildock/src/unified_host.rs) · [界面](../crates/snaildock-ui/src/) · [运行时](../crates/snaildock-runtime/src/) |
| muxd (`snaildock-muxd`) | 伪终端（PTY）、子进程、终端网格与解析状态、回滚历史、输出序号、严格只读订阅以及原子输入归属交接（`TransferOwners`） | [终端服务](../apps/snaildock-muxd/src/daemon.rs) · [终端协议](../crates/snaildock-terminal/src/mux_protocol.rs) |
| Hook CLI (`snaildock-hook`) | 供外部 Agent 与 Shell 调用的短生命周期命令行工具，负责投递 Hook 事件与发起 `ctl` 控制请求 | [Hook 工具](../apps/snaildock-hook/src/main.rs) |

### 进程内渲染与双窗口无感接力

`App` 直接在进程内运行 GPUI 与 `CAMetalLayer` 原生渲染，不再经过跨进程画面传输。升级时，旧实例 `App A` 在下载、验签、运行中换盘、启动待命实例 `App B`（`--standby-relay`）以及 `App B` 首帧同步预绘制期间始终保持正常交互。

待命实例 `App B` 以隐藏、只读、无启动副作用的方式连接 `muxd` 只读流并完成各窗口首帧绘制。确认交互安全点后，`App A` 短暂冻结新写入，通过私有 Unix Socket（`SCM_RIGHTS`）移交 `shell-ctl.sock`、`hook.sock`、`ctl.sock` 与本地媒体服务监听句柄，经 `muxd` `TransferOwners` 原子转移会话写权，再释放单实例锁与更新账本锁，由 `App B` 在数十毫秒内原位接管窗口与输入。升级操作与排障命令见[应用更新](updates.md)。

### 终端与离线 Hook 语义

`muxd` 通过 PTY 运行 Agent CLI（Claude Code、Codex、Antigravity 等）或用户 Shell。日常应用升级在 `muxd` 协议兼容时不重启 `muxd`，PTY 文件描述符、子进程 PID 与输出流连续保留。

同一数据目录始终只有一个活动 `App` 持有业务写权。当最后一个 `App` 完全退出后，`snaildock-hook` 会将携带 `event_id` 的 Hook 事件写入权限为 `0700`/`0600` 的私有持久队列 `hooks/pending_hooks.ndjson`，下一次 `App` 启动时按先进先出顺序消费并根据 `hooks/consumed_event_ids.json` 去重；需要即时应答的 `ctl` 控制请求在离线时明确返回 `app_offline`，在 `A -> B` 交接微窗口内收到 `handoff_retry` 时自动透明重试。

## 项目与本地数据

工作台按项目和 Worktree 组织会话。两个 Worktree 可以包含同名文件，文档会话保留所属工作目录，避免将一个分支的草稿写入另一个分支。具体操作见[文档工作台](workbench.md)。

正式版的本地数据目录为 `~/Library/Application Support/SnailDock/`。隔离开发实例使用 `~/Library/Application Support/SnailDockDev-<profile>/`。

| 路径 | 用途 |
| --- | --- |
| `workspace_state.json` | 项目和会话的工作区状态 |
| `settings.json` | 应用偏好设置 |
| `session_worktrees.json` | 会话与 Worktree 的关联 |
| `usage-index.db` | 用量及提示词索引 |
| `hooks/` | 离线 Hook 持久队列（`pending_hooks.ndjson`）与事件去重账本 |
| `update-v2/` | 独立双进程更新账本（`state.db`）、候选版本仓库、下载缓存、接力耗时指标（`relay_timings.jsonl`）和恢复信息 |

本地数据可能含有项目路径、提示词和账号信息。排查问题时仅分享必要且已脱敏的诊断字段。各 Agent 的登录、网络请求和服务端数据处理还取决于对应 CLI 的配置。

[返回文档首页](README.md)
