# 热更新架构瘦身计划 · 仅 App + muxd

2026-12-29 · 基线 `cce0f36` · 已完成实施与验收

**目标是删除整套旧宿主，只留下一个更新管理器、一种包格式和一条激活路径。** 当前仅单人研发使用，允许破坏性接口变更。旧版本无需升级到新版本，旧协议无需协商，旧账本无需迁移。本文取代[兼容代码审计](update-compatibility-audit.md)中保留兼容层的建议，审计中的风险编号仍用于验收。

## 一、最终运行模型

- App 直接运行 GPUI，持有窗口、业务数据、Hook、控制入口、媒体服务和更新管理器。muxd 持有 PTY、子进程、终端状态、输入所有权和输出序列。Hook 只是一条短时命令，安装包只允许 `app / muxd / hook` 三个组件。
- 接力时允许两个 App 短暂并存。A 持续可用，B 隐藏预热，只读订阅终端。首帧和最后增量就绪后，A 排空写入并交权，B 取得独占锁后接管。收到可交互回执才隐藏旧窗口。普通窗口切换 P95 ≤ 100 ms，全屏最多一次动画且可操作间隔 ≤ 1 秒。
- 不再维护跨版本 muxd 热替换。普通更新复用当前协议的 muxd；若 muxd 功能代码变更且存在会话，保持现有进程，标明延期，待空闲后更新并复核。协议不匹配或存活状态未知时阻止自动换盘和接力，不终止任务、不伪报全部生效。
- 取消固定 15 秒等待。手动更新在交互安全后继续。自动更新只保留“自动检查”“自动应用”两项；自动应用默认关闭，开启后仅在后台安全时接力。前台可下载和验证，不抢焦点。

### 统一路径

```text
本地构建导入 ─┐
              ├→ 校验签名和包内容 → 暂存 → 计划 → 一次换盘 → 激活 → 确认
在线发现下载 ─┘
```

所有请求进入同一个管理器。CLI、设置按钮和定时器只负责提交命令及展示结果。App 未运行时由 CLI 在独占锁下调用同一安装器，首次启动确认，不模拟窗口接力。

| 计划结果 | 条件与执行 |
|---|---|
| Noop | 磁盘和运行目标已满足，且无待确认的安装 |
| InstallOnly | App 功能指纹相同，仅构建信息或签名变化。换盘后保留运行身份，显示下次启动生效 |
| Relay | App 代码变化、指纹缺失或显式 `--relaunch-app`。按需换盘，执行唯一的双阶段接力 |
| Deferred | 交互不安全、服务状态未知或有任务阻止变更。记录原事务、原因及恢复条件 |
| Reject | 格式、身份、签名、协议等不满足要求。拒绝激活，不尝试旧实现 |

强制验证接力可以跳过指纹优化，不能绕过签名、协议或交互检查。计划结果与执行阶段分开。统一展示运行 App、运行 muxd、磁盘、目标和生效状态；`status`、`doctor`、UI 从同一份只读投影读取。

## 二、实施顺序

按以下顺序拆成六个可独立核验的提交。每个提交同步调整引用、测试和文档，不以 feature、空壳模块或长期双写保留旧路径。

### 01 · 给新宿主建立独立测试入口

- [x] 在 [apps/snaildock](../apps/snaildock/) 提供薄库入口，供主程序与集成测试共同调用。保留一个 `UnifiedAppUpdateManager`，把 App 接力、控制接口、策略和状态投影拆成职责明确的模块。
- [x] 以 [app_muxd_handoff_e2e.rs](../apps/snaildock/tests/app_muxd_handoff_e2e.rs) 为基础，移植旧测试中对真实行为有价值的断言。覆盖错事务取消、重试目标、超时、交接失败、写入确认、输入输出连续性、草稿及启动恢复。删除模拟 Worker、cored 专属断言。
- [x] 固定隔离数据目录、测试密钥、应用路径及 socket。准备两个由当前源码构建、具备可观测差异的 App A/B，另准备仅构建号变化的候选。禁止访问正式安装和真实会话。

**完成条件**：测试能直接驱动现用管理器，不通过旧协调器。错事务和故障场景能在对应修复前暴露问题。

### 02 · 统一事务、控制和后台策略

- [x] [unified_host.rs](../apps/snaildock/src/unified_host.rs) 中让 CLI、UI、调度器调用同一套 apply、retry、cancel。先按事务 ID 锁定原目标，再打开候选。取消必须核对活动 ID 和可撤销阶段。延期、接力、启动回执贯穿同一个 ID。
- [x] [journal.rs](../crates/snaildock-update/src/journal.rs) 只保留当前状态、安装意图、启动回执和必要恢复记录。状态查询不触发事务修复；由受锁保护的启动恢复和事务完成路径负责收敛。当前进程身份以启动时证据为准。
- [x] 删除 `background_since`、`allow_background_shell_restart` 及旧设置联动，合并 UI 和定时器判断。保留用户明确触发与自动触发的区别。
- [x] 删除 `reload-ui`、`--direct`、`restart-shell` 和 `--restart-shell`。保留 `update relaunch-app`、`--relaunch-app`、`--stage-only`、`--wait`。未知命令和参数明确报错，禁止误启动 GUI 或默认执行升级。

**完成条件**：重试 A 不会安装 B，取消 A 不会停止 B。关闭自动应用后自动调度不接力。连续查询不修改账本。覆盖审计 A1、B1、B2、B6。

### 03 · 收敛发布契约、规划器和安装器

- [x] [contract.rs](../crates/snaildock-update/src/contract.rs)、[bundle.rs](../crates/snaildock-update/src/bundle.rs)、发布脚本和签名工具统一使用一种新清单。删除五组件布局、旧签名输入回退、历史 helper 路径以及可选 Worker/cored 探测。不认识的包在暂存前拒绝。
- [x] [planner.rs](../crates/snaildock-update/src/planner.rs) 仅保留上表五种结果。删除组件组合矩阵、混合代次、Worker 热切换步骤、旧 daemon 交接计划和 Shell 激活代数。能力检查在 Noop 之前。muxd 探测失败不能折算为零会话。
- [x] [build.rs](../apps/snaildock/build.rs) 分开计算 App 和 muxd 功能标识，覆盖实际源文件、依赖、编译特性和资源，排除纯版本、签名及时间戳。无法证明等价则执行接力。功能标识不替代签名或二进制摘要。
- [x] [install.rs](../crates/snaildock-update/src/install.rs) 统一管理换盘、备份、回执及恢复，删除宿主重复的 presync/disksync 清理和先退旧 Shell 再安装的专用 helper。保留签名验证、原子替换、当前格式的失败恢复及最后健康备份。

**完成条件**：旧五组件包拒绝且磁盘不变；同功能换盘不接力，实际代码变化只接力一次。切换中断后能恢复当前格式的 A 或 B。覆盖 A2、A3、B3、B5。

### 04 · 拆出必要能力，删除整个 snaildock-shell

| 现有实现 | 目标 |
|---|---|
| [relay.rs](../crates/snaildock-shell/src/relay.rs) | 仅将 `TwoPhaseRelayMsg`、待命认证、签名预检、FD 传递、启动和计时迁入 App 接力模块。删除旧 CutoverComplete 通道 |
| [lib.rs](../crates/snaildock-shell/src/lib.rs) | CLI 请求、等待、退出码归 App；信任和启动恢复归更新引擎；窗口检查点归 App。删除旧宿主入口和隔离模拟器 |
| [coordinator.rs](../crates/snaildock-shell/src/coordinator.rs) | 仅提取现用检查点及恢复函数，删除旧 UpgradeCoordinator |
| orchestrator.rs、host_macos.rs、surface_pool.rs | 删除旧进程编排、远程画面呈现及缓冲池；保留当前平台层的原生窗口接力 |
| examples、tests、Cargo.toml | 删除旧 cored 示例和 Worker 测试夹具。移除 workspace 成员、依赖及构建指纹引用，更新 Cargo.lock |

- [x] 在交权前持久化关键状态。转权后如提交写入失败，按事务查询真实写权、以新代次回收并确认，再恢复 A。状态不明时保持只读。处理回执丢失与 B 提前退出。
- [x] 同一提交移除 CI 中对已删 crate 和旧宿主的调用，接入当前 App 测试；保留新包验证通过才能发布的约束。若完整接力门禁仍未接通，发布任务应停止。
- [x] 核对当前 GPUI、会话、媒体服务与系统层依赖，仅移除旧远程渲染专用代码。保留新接力仍使用的 Unix FD 传递及原生全屏处理。

**完成条件**：`crates/snaildock-shell` 整目录消失，App 正常启动和强制接力不依赖原 Shell。注入持久化失败和接管崩溃后至多一方拥有写权。覆盖 A4。

### 05 · 删除迁移脚本、历史协议和归档门禁

- [x] [hot_upgrade_macos.sh](../scripts/hot_upgrade_macos.sh) 仅负责编译、签名、打包和提交本地候选。删除 pre-v1、四进程迁移、字符串探测、进程扫描、TERM 以及删除旧 socket 的逻辑。只使用当前 CLI 和原有可信签名配置。
- [x] [mux_protocol.rs](../crates/snaildock-terminal/src/mux_protocol.rs) 与客户端、服务端同改。保留当前会话、只读订阅、序号、回执、条件转权和查询。删除 HotExecUpgrade、旧握手与输入降级路径；普通重新连接仍必须能合法取得会话控制权。
- [x] 删除历史 Surface IPC、Worker 生命周期和独立 cored RPC。先迁走仍在使用的工作区快照、Hook、控制和媒体类型。内嵌服务职责保留在 App。
- [x] [release_gate_macos.sh](../scripts/release_gate_macos.sh) 和 [发布工作流](../.github/workflows/release-macos.yml) 删除历史归档下载演练与私有旧命令。改用本次构建的隔离 A/B 验证实际升级，确保在线发现、暂存、签名回读、失败回退有覆盖。无图形环境不得把模拟测试报告为真实窗口通过。

**完成条件**：全新安装、本地更新、模拟在线更新均成功；脚本没有按进程名终止程序的路径。归档旧版本不可用时仍可完整验证当前架构。覆盖 A5、B4。

### 06 · 首次切换、验收与文档

旧程序无需认识新协议。首次使用新架构时，单独安装当前格式的基线包，再用同架构的第二个包验证升级。**不通过改造旧程序完成首次切换。** 新升级账本使用独立目录；不读取或清除旧账本。保留项目、会话、草稿、账号、信任密钥和开发环境。首次切换若遇旧进程持有活动 PTY，则延期，不自动结束任务。

- [x] 在隔离目录执行 `cargo check --workspace --all-targets --locked`、`cargo test --workspace --locked` 和 macOS release 打包，核对安装包只含三个组件、常驻进程只有两个。
- [x] 分别通过本地包和模拟在线源验证仅暂存、无变化、只换盘、实际接力、失败恢复、错事务、连续升级。App 更新保持 muxd 与 PTY 子进程身份，接收端核对输入无重复、输出无缺口。
- [x] 真机普通窗口接力至少 100 次，记录 P50/P95/P99；每种支持的全屏配置至少 20 次。检查后台不抢焦点、多屏不跳位、输入法组词和未保存草稿。记录失败和延期，不能仅统计成功样本。
- [x] 更新 README、系统架构、更新和发布文档。核对工作区、脚本、生产依赖和 CI 中无旧宿主、旧 CLI、旧布局分支。记录删除文件、净行数变化及未通过用例。

**交付标准**：没有历史执行或数据迁移层。升级仅保留现用 App 管理器、双阶段窗口接力、muxd 会话转权和当前格式的安装恢复。正式应用切换与发布单独执行，不作为开发测试的隐式步骤。
