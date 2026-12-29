# 热更新兼容代码审计

> 本文保留重构前的风险与依赖证据。项目已决定不支持历史版本，原文关于迁移、旧协议和归档演练的保留建议已由 [App + muxd 瘦身计划](app-muxd-refactor-plan.md) 取代。

2026-12-29 · 基准提交 `cce0f36` · 范围为 macOS 本地与在线更新、安装恢复、发布验证。本文是代码审计和清理建议。除测试结果及明确注明的历史现象外，风险来自静态调用链，尚未在正式应用上复现。

**先把双进程升级的执行路径与旧版读取、迁移、发布演练分开，再删旧实现。** 当前上线入口已经切换到 App + muxd，但仓库中仍有两套协调器、两套窗口交接代码和两种安装包布局。最值得先处理的是同一条命令在新旧协调器里有不同的效果。

## 1. 审计基线与调用边界

| 场景 | 实际入口与职责 | 清理边界 |
|---|---|---|
| 正常启动及接力 | [main.rs](../apps/snaildock/src/main.rs#L1874) → `run_unified_app_host` 或 `run_standby_relay_candidate` → [UnifiedAppUpdateManager](../apps/snaildock/src/unified_host.rs) | 新增修复及测试应落在这里 |
| CLI、设置、自动更新 | `ShellControlRequest`、`WorkerUpdateAction`、`start_background_scheduler` 分别进入同一个管理器 | 请求名称延续旧架构，部分行为仍不一致 |
| 发布与安装 | [contract.rs](../crates/snaildock-update/src/contract.rs#L431) 接受三组件或五组件清单；[打包脚本](../scripts/bundle_macos_app.sh#L510) 禁止旧助手进入新包 | App、muxd、Hook 是三个发布组件，只有两个常驻进程 |
| 历史归档演练 | [release_gate_macos.sh](../scripts/release_gate_macos.sh#L1634) 调用归档旧二进制的 `_isolated-shell-host`，新版本也会成为下一次演练的旧版本 | 删除测试入口前必须替换归档升级验证 |
| 共享基础设施 | [snaildock-shell](../crates/snaildock-shell/src/lib.rs) 仍提供信任配置、启动恢复、控制 IPC、CLI 退出码、等待、安装器和检查点 | 整个 crate 不能按名称删除 |
| 旧四进程运行时 | `run_immortal_shell`、`MacOsShellPresenter`、`ShellOrchestrator`、`UpgradeCoordinator`、Worker 共享画面与进程交接 | 未找到正常 App 调用 `run_immortal_shell`。部分下层实现仍服务隔离宿主和旧测试 |

历史 Build 22 → 23 观察到的 status/doctor 分歧、运行版本被目标版本覆盖、WaitingSafe 事务残留，在 `cce0f36` 已有相应修复。复核点包括 [实时状态同步](../apps/snaildock/src/unified_host.rs#L1180)、[组件身份](../apps/snaildock/src/unified_host.rs#L890)、[双进程部署判定](../crates/snaildock-update/src/lib.rs#L1404)、[事务收敛](../crates/snaildock-update/src/journal.rs#L769)。下面列出修复后仍存在的边界问题。历史临时目录崩溃与这些问题之间没有已证实的因果关系。

## 2. 先修复可能改变升级结果的行为

### A1 · 高优先级 · 重试和取消可能作用于其他事务

[新 CLI 处理](../apps/snaildock/src/unified_host.rs#L1225)和 [UI 处理](../apps/snaildock/src/unified_host.rs#L2885)均把重试交给 `apply_sync`，取消分支则丢弃传入的事务 ID。[apply_sync](../apps/snaildock/src/unified_host.rs#L1609) 先取当前暂存或部署目标，再把调用方的 ID 作为写入 ID。自动续办已能按候选查找等待中的事务，但显式重试没有先按 ID 读取原目标。[save_attempt_row](../apps/snaildock/src/unified_host.rs#L1150) 保留旧操作类型却允许写入新目标。

- 复现用例：A 等待、B 已暂存，执行 `retry A`。预期只重试 A 或明确拒绝已被替代的 A，不允许用 A 的记录安装 B。B 下载期间执行 `cancel A`，B 必须继续。
- 修复：CLI、UI 共用按 ID 校验事务的入口；在同一操作锁内核对阶段、原始目标、活动 ID 和取消令牌。未知 ID、不可重试及已提交请求返回明确结果。定义省略 ID 的取消策略。
- 旧 [retry_sync / cancel](../crates/snaildock-shell/src/coordinator.rs#L3338) 有相关校验。[R10](../crates/snaildock-shell/tests/r10_tx_tracking_cli_script_e2e.rs#L693) 测的是旧协调器，需移植到真实新入口。

### A2 · 高优先级 · 旧包读取能力与当前激活能力未分开

[清单验证](../crates/snaildock-update/src/contract.rs#L536) 同时支持三、五组件。[规划器](../crates/snaildock-update/src/planner.rs#L238) 按目标布局进入双进程或旧版规划；[新宿主](../apps/snaildock/src/unified_host.rs#L1703) 处理 Hot 时只关注换盘与是否接力，并未逐项执行旧版 Worker、cored、muxd 操作。重启分支也使用新待命入口。

- 影响：若受到信任的旧五组件候选通过了前置检查，解析成功不能证明新宿主能执行该计划。这里没有断言所有旧包都能通过版本与签名检查。
- 修复：明确分离“读取历史记录”“恢复已知健康备份”“从旧版迁入”“激活新候选”。新宿主在换盘前拒绝不支持的目标布局或进入独立迁移程序；专用计划只允许无需动作、只换盘、双窗口接力、延期、拒绝。
- 保留旧清单签名输入、组件名称、文件路径和历史数据库读取。回滚路径单独测试，不能用全局禁止五组件解析代替。

### A3 · 高优先级 · muxd 未知状态被折算成空会话

[活动采集](../apps/snaildock/src/unified_host.rs#L859) 在列会话失败时使用 0；[进程采集](../apps/snaildock/src/unified_host.rs#L950) 在连接或 ping 失败时返回 None。规划器对缺失 muxd 使用 `is_none_or`，而显式不可达分支要求存在记录。另有三处判断标准不同：

1. [Noop](../crates/snaildock-update/src/planner.rs#L240) 在 muxd 兼容性检查前返回。
2. [双进程规划](../crates/snaildock-update/src/planner.rs#L281) 接受协议重叠或旧的 daemon handoff 兼容，正常 App 接力并不替换 muxd。
3. [部署判定](../crates/snaildock-update/src/lib.rs#L1428) 使用哈希相同或协议重叠。未知组件还可能被当作可选项。

应明确区分无服务、已确认空闲、有会话、探测失败。以候选 App 能否连接存活 muxd、是否支持只读订阅及条件转权为准。状态未知时可以暂存，不宣告会话可保留。覆盖 ping 超时、list 失败、协议不重叠但 handoff 版本相同、旧 daemon 无新字段。不要把规划层风险等同于已发生终端丢失。

### A4 · 高优先级 · 接力关键写入失败仍可能继续交权

[接力提交](../apps/snaildock/src/unified_host.rs#L2535) 忽略 `save_relaunch_state` 结果，记录 Committed 的 [save_attempt_row](../apps/snaildock/src/unified_host.rs#L1164) 也忽略持久化错误。随后释放实例锁及引擎锁并发送 CommitOwnership。此时终端写权可能已经转给 B。旧恢复流程依赖事务和启动凭证，缺少记录会使接管结果难以判定。

关键写入改为返回错误，和非关键日志分开。交权前故障保持 A，转权后故障按实际代次查询并回收，确认回收成功再解冻；不可确定时禁止双方写入。注入数据库只读、磁盘满、回执丢失，验证单写者及重启恢复。不要单纯加一个提前返回而遗漏回收。

### A5 · 高优先级 · 本地一次性迁移仍能终止进程

[hot_upgrade_macos.sh](../scripts/hot_upgrade_macos.sh#L286) 搜索二进制字符串判断能力，[四进程迁移分支](../scripts/hot_upgrade_macos.sh#L426) 还按实时角色判断，扫描命令行、发送 TERM，等待最多约 6 秒后清理 socket。包含匹配可能触及其他命令，等待结束也没有以所有目标确已退出作为清理条件。另有独立 pre-v1 过渡逻辑。

优先采用版本化能力查询与有回执的退出请求。仅在明确识别旧架构时进入专用迁移脚本，核对可执行文件、PID 启动身份、数据目录及 socket 所有者。身份不明或超时则停止迁移，保留旧进程和 socket。测试两个 profile、相似命令行、过期 socket 和拒绝退出；仅在隔离环境使用替身进程验证。

## 3. 收敛重复实现与设置语义

| 项目 | 证据与影响 | 建议及验证 |
|---|---|---|
| B1 后台授权 | [调度器](../apps/snaildock/src/unified_host.rs#L2791) 的延期分支使用 `!act.app_active \|\| allow_bg`，应用在后台时即使关闭选项也会尝试 apply。定期自动安装分支未单独检查该选项。[安全检查](../crates/snaildock-update/src/planner.rs#L1087) 只确认静默重启时应用不在前台。旧 `background_since` 只有初始化和占位读取 | 把“是否允许自动接力”和“现在是否安全”拆开，保留用户明确发起的事务来源。验证前后台 × 开关 × 手动/定时/延期续办，不恢复固定 15 秒等待 |
| B2 设置联动 | [工作区](../crates/snaildock-ui/src/workspace.rs#L1416)及[设置窗口](../crates/snaildock-ui/src/settings_window.rs#L847) 各自实现三个开关联动，后台重启文案仍指向外壳 | 统一一处策略，明确是否允许用户只自动下载而不自动接力。沿用旧配置键读取，调整文案和默认值时保留既有选择 |
| B3 安装意图和备份 | [只换盘](../apps/snaildock/src/unified_host.rs#L1710)、[原地完成](../apps/snaildock/src/unified_host.rs#L1818)、[接力前预同步](../apps/snaildock/src/unified_host.rs#L2009) 重复拼装或清理安装状态。前两处对 release、模式和备份所有者的校验不完全一致 | 让安装器统一拥有安装意图和备份清理。按实际所有者、来源版本、目标树、回执状态核对；测试连续换盘 A→B→C、延期重试、崩溃后恢复 |
| B4 旧版能力探测 | [构建脚本](../scripts/hot_upgrade_macos.sh#L286) 用字符串存在性推断新旧 CLI。旧 CLI 保留别名后，字符串存在不能保证运行的宿主具备对应能力 | 对已知新版本查询显式能力与当前数据目录的活动宿主。未知老程序继续无执行探测，避免启动 GUI。把磁盘与运行宿主不同代纳入测试 |
| B5 代码指纹 | [build.rs](../apps/snaildock/build.rs#L3) 注释称排除 UI，实际包含 UI、整个旧 Shell 源码目录，且仅列出部分 GPUI 文件。依赖锁和编译选项没有完全进入这一标识 | 单独改旧宿主代码可能触发多余接力，遗漏运行依赖也可能跳过必要接力。把标识绑定到实际 App 的源文件、受影响依赖、特性和嵌入资源。缺失或版本不明则保守切换。签名和完整性仍独立校验 |
| B6 状态读取副作用 | [status 与 doctor](../apps/snaildock/src/unified_host.rs#L1180) 需要同步实时信息；[同步过程](../apps/snaildock/src/unified_host.rs#L630) 会写组件表并处理旧角色。历史数据库与实时进程可能处于不同代 | 分离观测、投影和修复。读取时不推进安装事务；旧记录清理放到已确认迁移的单写者阶段。回归只读数据目录、旧数据库和连续 status/doctor 查询 |

## 4. 退役清单与保留条件

### 4.1 可先做的低风险清理

- 清理未参与判断的 `background_since`、占位读取以及已经失真的 Tier 1/Tier 2 注释。[主程序帮助](../apps/snaildock/src/main.rs#L1798) 仍列出 `--direct`，当前普通入口已统一；[平台重启](../crates/snaildock-platform/src/lib.rs#L483) 仍转发 `SNAILDOCK_DIRECT_GPUI`。先标明兼容空操作，再决定何时停止转发。
- `reload-ui` 现在通过 [ReloadUi](../apps/snaildock/src/unified_host.rs#L1253) 启动整 App 接力。应在帮助里标明实际影响，旧别名不再增加新语义。`--restart-shell` 映射为 `--relaunch-app`，暂时保留脚本兼容。
- [旧 UI 入口](../crates/snaildock-ui/src/lib.rs#L206) 和 [run_immortal_shell](../crates/snaildock-shell/src/lib.rs#L1960) 在仓库 Rust 调用点搜索中仅见定义。先让默认构建排除入口并检查 macOS 构建、示例和外部依赖，再删其独占实现。不要连带移除仍用于进程内回调的 `remote_hooks`。

### 4.2 隔离后再退役

| 模块 | 现有依赖 | 可移除条件 |
|---|---|---|
| [coordinator.rs](../crates/snaildock-shell/src/coordinator.rs)、[orchestrator.rs](../crates/snaildock-shell/src/orchestrator.rs)、[host_macos.rs](../crates/snaildock-shell/src/host_macos.rs)、[surface_pool.rs](../crates/snaildock-shell/src/surface_pool.rs) | 四个文件共 13,635 行，含旧 Worker、cored、画面切换以及仍复用的恢复和测试代码。行数为审查范围，不是可删行数 | 先抽出公共控制、信任、恢复、检查点，隔离旧协调器及专用渲染。迁走仍有效的测试断言，证明正式构建不再依赖后删除 |
| [relay.rs](../crates/snaildock-shell/src/relay.rs) | 旧 `wait_for_cutover`、`spawn_relay_candidate_shell` 仍由旧协调器调用；现用 `TwoPhaseRelayMsg`、带 FD 的消息、待命认证和 `spawn_standby_relay_candidate_app` 同文件 | 分出旧单次回执通道。保留双阶段通道、认证、超时与故障恢复。不能仅按 `relay` 名称整体删 |
| [main.rs](../apps/snaildock/src/main.rs#L1077) 中隔离宿主、模拟 Worker、旧文件名分派，以及 [cored 示例](../crates/snaildock-shell/examples/snaildock-cored.rs) | 发布演练及旧测试。新 App 默认没有常驻 worker 或 cored | 用独立演练工具或测试特性替代；验证归档旧包升级、首次引导、失败回滚。不能把“仅验证暂存”当作完整接力 |
| [本地迁移脚本](../scripts/hot_upgrade_macos.sh#L426) 的 pre-v1 与四进程分支 | 用户可能直接从历史版本跨代升级 | 明确最老受支持来源，分别演练。若只支持手动迁移，发布说明须包含数据备份、会话限制及恢复方式。尚无依据指定截止版本 |
| [旧规划](../crates/snaildock-update/src/planner.rs#L354)、Worker/cored 状态与历史组件 | 已发布清单、旧账本、备份和归档验证 | 区分只读解码与执行。先冻结历史格式样本，保留旧数据加载和回滚选择，再移除新 App 不执行的旧步骤 |

### 4.3 保留为兼容边界

- 已签名清单里的 `shell`、旧组件路径及签名输入。新界面可以显示 App，禁止改写历史签名数据。
- [协议](../crates/snaildock-domain/src/surface_protocol.rs) 的已有序列化字段、枚举顺序、socket 路径、设置键和数据库字段。内部类型可改名，跨版本编码要保留固定样本测试。不要用批量字符串替换完成迁移。
- [mux 协议](../crates/snaildock-terminal/src/mux_protocol.rs#L170) 的旧 Attach、ClaimInput、写入回执，以及新版 TransferOwners、QueryTransfer。活跃终端可跨多个 App 版本，不能靠 App 最低版本推断 muxd 的能力。普通升级不调用 HotExecUpgrade，不代表管理和历史恢复路径可直接删除。
- 离线安装、无控制端时的首次启动、签名与包布局白名单、防回退、租约、启动回执和受控备份。打包脚本中禁止旧助手进入新包的检查属于主动防护。

## 5. 建议的提交顺序

1. **先补新入口回归。** 覆盖 A1–A5 和 B1。将 CLI、UI、自动调度三条入口放进同一组行为测试。使用临时数据目录和模拟候选，避免触碰正式应用。
2. **先修语义，再抽公共代码。** 分开提交事务目标绑定、协议能力与旧布局隔离、交权失败恢复、迁移安全、策略设置。每次修复保留失败样例。
3. **统一安装与状态边界。** 一个安装器处理换盘和备份，一个状态投影供 CLI、UI、doctor 使用。保持运行版本、磁盘版本、功能兼容版本和目标版本独立。
4. **迁移 CI 与测试。** [发布工作流](../.github/workflows/release-macos.yml#L196) 同时跑新旧测试。旧测试继续证明历史可读性，新测试必须证明实际双进程入口。新增真实三组件旧包到三组件新包、历史五组件迁入、错误旧包逆向激活三条不同用例。
5. **最后缩小生产构建。** 先分离旧宿主及归档工具，再删除没有调用者的入口、无用渲染代码和临时别名。每步比较发行包内容、启动路径和功能指纹；不要把目录删除或行数下降当成验收。

最终验收覆盖无变化换盘、实际代码变化接力、连续两次换盘、前后台和全屏、多窗口、终端持续输入输出、旧协议 muxd、磁盘写失败、B 在转权前后崩溃及恢复。记录首帧、冻结、可操作耗时和接收端内容。旧宿主性能测试不能证明新版 App 的窗口体验。

## 6. 本次验证及局限

| 回归测试 | 结果 | 覆盖边界 |
|---|---|---|
| [R07 混合状态规划](../crates/snaildock-update/tests/r07_mixed_state_planner_e2e.rs#L333) | 通过 | 旧组件组合与账本重新打开后的结果 |
| [R10 错误事务取消、目标锁定](../crates/snaildock-shell/tests/r10_tx_tracking_cli_script_e2e.rs#L693) | 通过 | 旧协调器，不能排除 A1 |
| [双进程版本、状态收敛与签名保护](../apps/snaildock/tests/app_muxd_handoff_e2e.rs#L1071) | 通过 | 隔离构建及模拟运行状态。沙箱内 hdiutil 无法创建 DMG，沙箱外同一用例通过 |

复核命令在仓库根目录执行，依赖已缓存的 Rust 依赖和 macOS 镜像工具。

```bash
cargo test --offline --locked -p snaildock-update --test r07_mixed_state_planner_e2e
cargo test --offline --locked -p snaildock-shell --test r10_tx_tracking_cli_script_e2e r10_coordinator_cancel_wrong_tx_retry_target_lock_and_multiwindow_dedupe
cargo test --offline --locked -p snaildock --test app_muxd_handoff_e2e two_process_status_doctor_parity_four_versions_convergence_and_codesign_guard
```

没有执行正式应用升级、归档发布门禁、完整测试矩阵或原生窗口性能测试。仅见定义的结论限于仓库内静态搜索，未排除外部调用者。尚未确定旧版支持期限，暂不建议删除格式读取与受控恢复代码。

[返回文档首页](README.md)
