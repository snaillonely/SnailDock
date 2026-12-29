# 应用更新

SnailDock 在 `App + muxd` 双进程架构下统一了本地升级与在线升级机制。下载、签名校验、磁盘换盘、待命实例冷启动与首帧预绘制均在旧窗口正常可操作时后台完成，就绪后再通过双窗口重叠接力在百毫秒级切换窗口与输入权，同时保持 `muxd` 终端与 Agent 任务不断连。

## 检查并应用更新

### 在线更新

如果 SnailDock 安装在「应用程序」目录，打开终端，在同一个 Shell 中依次执行以下命令。应用安装在其他位置时请调整第一行路径。

```bash
SD="/Applications/SnailDock.app/Contents/MacOS/snaildock"
"$SD" update check --json
"$SD" update status --json
```

发现可用版本后，保持应用运行，依次执行准备与应用命令。日常升级无需附加额外重启参数：

```bash
"$SD" update prepare --json
"$SD" update apply --wait --json
```

### 本地构建与升级

日常本地验证与升级统一通过脚本完成，无需额外指定重启标志：

```bash
./scripts/hot_upgrade_macos.sh --wait
```

若使用独立开发实例避免影响正式版，指定 `--profile <slug>`（调试构建可使用 `debug --offline --profile <slug>`）：

```bash
./scripts/hot_upgrade_macos.sh debug --offline --profile dev1 --wait
```

- `--stage-only`：仅完成签名校验与候选入库，不换盘、不启动待命实例。
- `--relaunch-app`：即使可复现的应用功能代码标识未变化（例如仅构建号或签名变化），也显式执行一次待命预热与双窗口接力以验证新包。

## 升级决策与状态进度

本地包与在线源共用同一套五结果升级规划器（`Noop`、`InstallOnly`、`Relay`、`Deferred`、`Reject`）以及独立账本目录 `update-v2/`。`update status` 与 `update doctor` 只读展示当前运行版本、磁盘已安装版本、代码兼容版本与目标期望版本，查询过程不产生写账本副作用。当候选包仅变更构建号或签名、应用功能代码标识完全一致时，系统执行 `InstallOnly` 后台原地换盘并自动清理本次受控备份，无需重启或接力运行中的 `App`。

| 状态 | 含义 | 建议操作 |
| --- | --- | --- |
| Ready | 候选版本已通过验证并入库 | 可以执行 `update apply` |
| WaitingSafe | 正在等待交互安全点 | 完成输入法组词、鼠标拖动、原生弹窗或文件保存后自动或手动继续 |
| Installing (`committed_handoff`) | 已完成写权转移并进入新旧窗口交接 | 使用 `--wait` 时会自动跨进程追踪原 `tx_id` 直至启动确认 |
| FullyApplied | 更新已完成（含双窗口接力生效或代码一致的原地换盘） | 无需继续操作 |
| RecoveryRequired | 当前状态无法安全地自动处理 | 保留安装包、备份和诊断信息，先运行 `update doctor` |

需要显式重新接力验证当前磁盘应用包时，可执行：

```bash
"$SD" update relaunch-app --wait --json
```

## 失败后如何处理

先运行只读诊断。应用未运行时，状态来自本地账本（标记 `live-not-probed`），不会误报实时进程健康。

```bash
"$SD" update status --json
"$SD" update doctor --json
```

- **网络中断**：检查代理和网络连接。满足续传条件时可以复用已下载的部分。
- **磁盘写入失败**：确认应用已复制到可写位置，检查可用空间。不要直接在挂载的 DMG 内更新。
- **校验失败**：确认安装包与发布清单来自同一版本和渠道。不要跳过签名检查或手工替换应用内的组件。
- **待命预热崩溃或离线启动失败**：在线接力时若待命候选崩溃，旧窗口与 `muxd` 会话保持原状运行，并自动将磁盘应用包有界回退至上一健康备份（单事务最多自动回退 1 次）。若应用未运行时离线换盘后首次启动失败，可在应用关闭状态下执行受锁保护的离线回退：

```bash
"$SD" update rollback --reason "候选版本首次启动异常" --json
```
- **切换延期或等待超时**：核对原事务状态。可重试的操作使用 `update retry`，只有可撤销阶段才能取消；`--wait` 等待超时不会自动重复发起升级。

将下面的值替换为状态输出中的实际事务 ID，按需选择一条命令：

```bash
TX_ID="替换为实际事务 ID"
"$SD" update retry "$TX_ID" --wait --json
```

```bash
"$SD" update cancel "$TX_ID" --json
```

请求应用更新时，退出码 `0` 表示所请求范围已完成，`2` 表示已安全受理并等待后续条件或等待超时，`1` 表示失败或需要恢复。

## 实现与测试

[更新引擎](../crates/snaildock-update/src/)验证 Ed25519 发布清单、DMG 归档摘要和 Apple 代码签名身份，并将候选版本保存到本地仓库。[应用宿主与双阶段接力协调器](../apps/snaildock/src/unified_host.rs)负责运行中换盘、待命实例预热、`SCM_RIGHTS` 监听句柄交接、`muxd` 原子会话写权转移及启动回执确认。更多架构细节见[系统架构](architecture.md)与[安全与发布](release.md)。

[返回文档首页](README.md)
