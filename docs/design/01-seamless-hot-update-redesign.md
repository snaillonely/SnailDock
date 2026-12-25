# SnailDock 三层热更新架构与故障恢复

适用于 macOS 原生三层架构（Tier 1 Shell + Tier 2 UI Worker + Tier 3 muxd/cored）。

**常规升级时，Shell 保留原生窗口，后台服务先接管，再切换 UI Worker。** 判断升级结果时要分别看运行中的 Worker、磁盘上的应用包和运行中的 Shell。新界面可用时，应用包可能仍在等待同步。即使同步成功，新 Shell 也要到下次启动才会运行。

## 1. 三层架构与状态归属

| 层级 | 持有的状态 | 升级时的处理 |
|---|---|---|
| Tier 1 · [Shell](../../crates/snaildock-shell/src/lib.rs) | 真实的 `NSWindow`、键鼠与输入法事件、画面展示和升级事务 | 常规升级保留窗口及其 Space、Split View 配对、层级和最小化状态 |
| Tier 2 · [UI Worker](../../apps/snaildock-ui-worker/src/bridge.rs) | GPUI 视图、布局、焦点与草稿 | 新旧进程短暂并存，通过快照交接界面状态 |
| Tier 3 · muxd 与 cored | muxd 持有 PTY 和子进程，cored 管理业务写入、Hook、控制与媒体服务 | 各自接管并验证，会话生命周期独立于 Worker |

跨进程重建窗口很难恢复原生全屏和跨应用层级。将 GPUI 放在独立的 Worker 中，既能保留原窗口，又能在新版渲染进程崩溃时切回旧画面。旧版双窗口交接已移除。

### 画面与原生交互

- [GPUI 的 `remote_mac` 后端](../../vendor/gpui/)通过 `Application::with_remote_surface` 启动无窗渲染。Worker 将 Metal 画面写入共享 `IOSurface`，Shell 通过 `CALayer.contents` 展示。拖动缩放时按 128 像素分桶复用缓冲区，裁剪出可见区域。无 GPU 的测试环境可使用 `ShmFd`。
- Shell 缓存 Worker 异步推送的光标位置，供 `NSTextInputClient` 同步查询，避免输入法等待跨进程响应。Shell 也托管 `WKWebView`，Worker 只需同步位置、可见性和 URL。
- [HostSurfaceProtocol](../../crates/snaildock-domain/src/surface_protocol.rs) 使用 `HSP1` 帧协商 `hot_update_v2` 和 `shell_bundle_sync_v1` 等能力。Worker 在 GPUI 主线程按序处理输入确认、快照导出和探活请求。

## 2. 更新入口

[工作区](../../crates/snaildock-ui/src/workspace.rs)通过 Worker 桥接层发起请求，[命令行](../../apps/snaildock/src/main.rs)通过本地控制套接字 `shell-ctl.sock` 联系 Shell。在线升级、界面重载和应用重启由 [ShellOrchestrator](../../crates/snaildock-shell/src/orchestrator.rs) 串行执行，使用 `tx_id` 区分每次操作。

| 操作 | 入口与行为 |
|---|---|
| 手动或自动升级 | UI 下载并暂存版本后提交给 Shell。[本地升级脚本](../../scripts/hot_upgrade_macos.sh)默认用 `snaildock --submit-upgrade <slot_dir>` 提交已暂存的版本槽 |
| 同版本重载 | `--reload-ui` 用当前 Worker 的程序和版本重新执行界面交接，跳过后台升级、版本槽提交和应用包安装 |
| 重启应用 | `--restart-shell` 安排当前进程退出后重新打开应用，保留 muxd 的 PTY 会话和 cored。原生窗口会重建，重启事务提交只表示已安排重启 |
| 完全退出 | 走正常退出清理路径，包括请求关闭 cored。需要保留会话并换用新外壳时使用重启 |
| Direct 或离线安装 | `--direct` 在单进程内运行界面。更新时保存状态并退出，再由 `--install-bundle-offline` 替换应用包。脚本可用 `--offline-install` 显式选择此路径 |

## 3. 验证发布包并选择升级路径

[打包脚本](../../scripts/bundle_macos_app.sh)将 Shell、Worker 和两个后台服务打入 `SnailDock.app`，由内向外签名。[发布流程](../../.github/workflows/release-macos.yml)生成并校验 `latest-v2.json` 和 `latest-v2.json.sig`。

1. **验证来源。** [更新器](../../crates/snaildock-runtime/src/updater.rs)优先读取 GitHub Release 的 `latest-v2.json`，用受信公钥验证配套的 Ed25519 签名。存在 V2 清单时，缺签或验签失败都会终止更新。仅在没有 V2 清单时才走历史发布发现逻辑。正式远程更新不能靠本地开发密钥补签。
2. **暂存版本。** 下载时核对 SHA-256，解包后检查应用版本、架构和签名。[ReleaseSlotStore](../../crates/snaildock-sys/src/trust.rs) 将原始清单、签名、Worker、随包提供的后台程序和应用包副本暂存到版本目录。此时活动版本尚未改变。
3. **由 Shell 复核。** Shell 拒绝黑名单版本，调用 `verify_slot_integrity` 复核清单签名和槽内组件摘要，核对请求版本，再按[已验签清单](../../crates/snaildock-domain/src/surface_protocol.rs)的 `effective_tier_for_shell` 分级。

| 判定条件 | 执行路径 |
|---|---|
| 清单指定 `ShellRequired`、Shell ABI 不一致，或当前 Shell 低于 `min_shell_version`，任一成立 | 跳过后台换代和 Worker 交接，直接处理完整应用包，等待新 Shell 启动 |
| 其余情况为 `WorkerAndDaemon` | 依次处理槽内的 muxd、cored，再切换 Worker。是否尝试后台升级取决于候选文件和连接配置 |

**必须更新 Shell 时**，只要还有原生全屏窗口，默认就记录待安装任务，等所有窗口退出原生全屏后重试。`--force-fullscreen` 可跳过这次等待。允许立即安装时，Shell 在文件锁保护下同步应用包，不会自行重启。全屏延迟和已安装待重启都可能返回 `DeferredShellRequired`，需结合 `shell_bundle_updated` 和待安装记录区分。

## 4. 兼容升级如何保留会话和窗口

### 后台服务先接管

Shell 先处理 muxd，再处理 cored。槽内有候选程序但未配置对应套接字时，事务的 `components` 会记录跳过原因。已尝试的接管若验证失败，本次升级在启动候选 Worker 前终止。两个服务各有 4 秒的接管后验证窗口。

| 服务 | 交接方式 | Shell 如何确认接管 |
|---|---|---|
| [muxd](../../apps/snaildock-muxd/src/daemon.rs) | 暂停读取，保存终端检查点，保留监听和 PTY 文件描述符，通过 `execv` 在原进程内换版 | 收到 `HotExecScheduled` 后重新连接，检查 PID 不变、`exec_generation` 递增、目标版本和最低协议要求，以及原有活动会话 ID 与子进程 PID |
| [cored](../../apps/snaildock-cored/src/main.rs) | 启动新进程，传递业务快照，并通过 `SCM_RIGHTS` 移交 RPC、Hook、控制和媒体监听描述符 | 通过 RPC 确认响应来自接管的新 PID，核对目标版本、协议、媒体端口和未倒退的写权限代次 |

muxd 保留父子进程关系，并通过 `WriteInputOp` 对重试的终端输入去重。cored 等待进行中的写入排空，超时则中止交接。新进程沿用媒体端口与令牌，通过 `generation_id` 拒绝旧 Worker 的写入，并通过 `ClaimSideEffectOp` 防止重复执行操作。两套去重记录都随服务交接。

后续界面回滚只恢复旧 Worker，已经接管的后台服务会继续运行。

### Worker 如何从预热到接管

以下为 [Shell 调度器](../../crates/snaildock-shell/src/orchestrator.rs)和 [Worker 桥接层](../../apps/snaildock-ui-worker/src/bridge.rs)的默认时序。

1. **预热。** 旧 Worker 仍为 Active，继续接收输入。候选 Worker 以只读 Shadow 身份在独立缓冲区绘制，Shell 最多等 6 秒获取预热首帧。
2. **等待交互空闲。** 鼠标已松开、输入法已结束组词且连续 150 毫秒无输入时才继续。等待 5 秒仍不满足条件就取消本次切换，保留旧界面。
3. **冻结并导出。** Shell 记录输入序号，开始缓存新事件，向旧 Worker 发送 `FreezeAndExportHandoff`。旧 Worker 最多等待主队列 250 毫秒，随后导出包含布局和草稿等状态的 `HandoffEnvelope`。Shell 在 400 毫秒内未收到快照就中止切换，向旧 Worker 释放缓存输入。
4. **移交写权限和画面。** 配置了 cored 时，Shell 为候选 PID 申请新的 Generation，用于限制写入。随后通过 `PromoteToActive` 发送快照和已缓存的输入。每个未最小化窗口都须在 300 毫秒内产生比预热帧更新的帧。若接管消息发送失败或新帧超时，Shell 尝试恢复旧 Worker 的写权限并释放缓存输入。通过后，Shell 切换画面和输入目标，补发晚到事件，让旧 Worker 进入 Standby。
5. **观察。** Shell 保留旧 Worker 3 秒，监测候选进程和心跳。对支持 `hot_update_v2` 的 Worker，还约每 120 毫秒探测一次主线程。候选进程退出会触发回滚。心跳或主线程响应停滞超过默认的 600 毫秒阈值也会触发回滚。

**回滚时如何避免重复提交命令？** Shell 恢复旧画面，为旧 Worker 重新申请写权限。对观察期记录的输入，Shell 跳过候选已确认处理的序号，再排除回车、带换行的输入法提交和菜单动作，只回放其余未确认事件。被暂扣的事件数见 `withheld_side_effect_inputs`。输入屏障和观察期缓存各有 4096 条上限，不能据此承诺所有输入都能回放。若旧 Worker 无法重新取得写权限，事务进入 `RecoveryRequired`。

## 5. 提交、安装与下次启动

观察通过后，Shell **先写活动版本槽，再关闭 Standby**。切换槽位时，原活动槽成为上次可用版本（Last Known Good）。写入失败仍可恢复旧 Worker。提交成功后，Shell 才尝试把暂存的完整应用包同步到磁盘。

普通升级和必须更新 Shell 的路径共用[应用包同步函数](../../crates/snaildock-sys/src/fd_passing.rs)，同卷时优先用 APFS 的 `renamex_np(RENAME_SWAP)` 原子交换，跨卷时走备用安装流程。同步失败时保留待处理记录。[Shell 启动](../../crates/snaildock-shell/src/lib.rs)和退出原生全屏时都会尝试恢复待安装任务。恢复安装不会替换已经运行的 Shell 进程。

启动时，`resolve_binary_for_shell` 依次查找活动槽、上次可用槽和应用内置程序。若版本已被隔离、槽内缺少对应程序或槽版本低于当前 Shell，则跳过该槽，避免重启后又加载旧组件。

## 6. 如何判断更新结果

先用 `snaildock --shell-status` 查询运行状态，再按 `tx_id` 查找 `<data_dir>/releases/transactions/` 下的事务记录。相同版本可能多次重试或重载，排查时应核对操作类型和组件结果。

| 事务状态 | 含义与核对项 |
|---|---|
| `Committed` | 对版本升级，活动槽已提交。核对 `shell_bundle_updated` 和 `shell_relaunch_recommended` 判断是否同步了应用包、是否建议重启 |
| `CommittedBundleSyncPending` | 新 Worker 已生效，应用包同步失败。检查 `bundle_sync_error` 和 `pending_shell_swap.json`，保留暂存包供重试 |
| `DeferredShellRequired` | 本次没有切换 Worker。核对待安装任务和磁盘版本，区分等待退出全屏与等待重启 |
| `RolledBack` | 已放弃候选或切回旧 Worker。检查失败阶段、暂扣输入和版本黑名单 |
| `Failed` / `RecoveryRequired` | 前者表示执行失败，查看 `error` 和 `components`。后者表示恢复未完成，优先核对 cored 写权限和当前 Worker |

UI 等待 25 秒后可能提示仍在确认，事务长时间无进展也可能触发超时提示。提示本身不会取消 Shell 事务。重试前先核对事务终态及 `active_release.json`，避免重复提交。

## 7. 验收目标与回归测试

下表列出常规升级的验收目标。故障回滚时的输入回放限制见第 4 节。

| 维度 | 验收标准（SLO） | 测试手法 |
|---|---|---|
| **视觉无感** | 常规更新（含原生全屏 & Split View）**0 黑帧、0 Space 切换、0 像素偏移** | 录屏逐帧 Diff + 查询切换前后 `CGWindowID` 与 Space ID 一致性 |
| **正常切换输入** | 持续 20 次/秒打字 + 中文拼音选词期间触发更新，**0 丢字、0 乱序、IME 不中断** | 合成事件注入校验端到端字符序列 |
| **自愈回滚** | 在候选 Worker 第 5 帧注入 `panic!`，**< 50ms 自动切回旧 Worker**，窗口与输入不断 | 混沌故障注入测试 |
| **会话零损** | Agent/Shell 以 10MB/s 持续输出 + 并发 `snaildock-hook` 回调期间连升 10 次，**SHA-256 校验输出 0 字节丢失、0 失败请求** | `yes`/`seq` 哈希流比对 + Hook 压测 |
| **长期稳定** | 连续热更新 100 次，Tier 1 内存增长 < 5MB，**无 FD 或 `IOSurface` 泄漏** | `lsof` / `vmmap` 自动化回归 |

回归用例见 [Shell 交接与故障注入](../../crates/snaildock-shell/tests/seamless_slo_e2e.rs)、[muxd 会话与幂等写入](../../apps/snaildock-muxd/tests/mux_e2e.rs)和 [cored 接管与去重](../../apps/snaildock-cored/tests/cored_e2e.rs)。运行 Shell 集成测试前应从同一提交重建 Worker、muxd 和 cored，避免旧辅助程序干扰版本校验。
