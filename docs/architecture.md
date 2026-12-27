# 系统架构

SnailDock 将原生窗口、界面渲染和后台会话放在不同进程中。用户切换项目或重载界面时，终端仍由后台服务管理。理解各进程持有的状态，有助于判断一次操作会影响哪些会话。

## 进程与职责

| 进程 | 持有的状态 | 代码入口 |
| --- | --- | --- |
| Shell | AppKit 窗口、焦点、输入法、画面展示和更新事务 | [snaildock-shell](../crates/snaildock-shell/src/) |
| UI Worker | GPUI 视图、布局、编辑状态和 Metal 渲染 | [进程桥接](../apps/snaildock-ui-worker/src/bridge.rs) · [界面](../crates/snaildock-ui/src/) |
| muxd | 伪终端（PTY）、子进程、终端网格、输入归属和输出序列 | [终端服务](../apps/snaildock-muxd/src/daemon.rs) |
| cored | 业务写入权限、Hook、控制请求和本地媒体服务 | [核心服务](../apps/snaildock-cored/src/main.rs) |

### 输入与画面

Shell 从原生窗口接收键盘、鼠标和输入法事件，按序交给活动 Worker。Worker 把画面绘制到共享的 IOSurface，Shell 在窗口图层上展示。窗口尺寸变化时，Shell 依据窗口和渲染缓冲区的标识筛选可展示的帧。

候选 Worker 可以在后台准备布局和画面。切换前，Shell 检查可见窗口、画面就绪状态和交互安全条件，再交接业务写权和输入路由。终端输出、文档保存等操作各有自己的确认机制，收到按键只表示输入已送达，不能证明命令或写入已完成。

相关接口见[跨进程协议](../crates/snaildock-domain/src/surface_protocol.rs)、[窗口协调器](../crates/snaildock-shell/src/orchestrator.rs)和[渲染缓冲区](../crates/snaildock-shell/src/surface_pool.rs)。

### 终端与后台服务

muxd 通过 PTY 运行 Agent CLI 或 Shell。兼容的服务接管可以保留 PTY 文件描述符和子进程关系。若唯一持有 PTY 的进程意外退出，会话可能无法恢复。主动关闭仍在执行任务的会话也可能中断命令。

cored 用代次标识限制写入权限。交接时先排空正在执行的写入，再更新活动代次。遇到响应丢失，应核对实际服务状态和操作记录，避免重复提交有外部影响的命令。

## 项目与本地数据

工作台按项目和 Worktree 组织会话。两个 Worktree 可以包含同名文件，文档会话需要保留所属工作目录，避免将一个分支的草稿写入另一个分支。具体操作见[文档工作台](workbench.md)。

正式版的本地数据目录为 `~/Library/Application Support/SnailDock/`。默认开发实例使用 `~/Library/Application Support/SnailDockDev/`。

| 路径 | 用途 |
| --- | --- |
| `workspace_state.json` | 项目和会话的工作区状态 |
| `settings.json` | 应用偏好设置 |
| `session_worktrees.json` | 会话与 Worktree 的关联 |
| `usage-index.db` | 用量及提示词索引 |
| `update/` | 更新账本、候选版本、下载缓存和恢复信息 |

本地数据可能含有项目路径、提示词和账号信息。排查问题时仅分享必要且已脱敏的诊断字段。各 Agent 的登录、网络请求和服务端数据处理还取决于对应 CLI 的配置。

[返回文档首页](README.md)
