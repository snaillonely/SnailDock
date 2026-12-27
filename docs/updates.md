# 应用更新

SnailDock 可以在保留原生窗口的情况下切换兼容的界面组件。更新涉及窗口宿主时，需要重启应用。请在离开全屏、完成输入并保存重要草稿后安排重启。

## 检查并应用更新

如果 SnailDock 安装在「应用程序」目录，打开终端，在同一个 Shell 中依次执行以下命令。应用安装在其他位置时请调整第一行路径。

```bash
SD="/Applications/SnailDock.app/Contents/MacOS/snaildock"
"$SD" update check --json
"$SD" update status --json
```

发现可用版本后，保持应用运行。先下载并验证候选版本，再请求应用更新。

```bash
"$SD" update prepare --json
"$SD" update apply --wait --json
```

`--wait` 等待本次操作的结果。等待超时后，后台事务可能仍在继续。请记录 `tx_id`，查询状态后再决定是否重试。

## 如何判断进度

“已下载”“已安装”和“正在运行”描述不同阶段。比如，新应用包已经写入磁盘，当前窗口仍可能由等待重启的 Shell 持有。

| 状态 | 含义 | 建议操作 |
| --- | --- | --- |
| Ready | 候选版本已通过验证 | 可以请求应用更新 |
| WaitingSafe | 正在等待适合切换的时机 | 完成输入法组词、拖动或保存操作，查看延期原因 |
| PartialCompatible | 部分组件已更新，其他组件仍以兼容版本运行 | 查看延期组件和原因，避免反复重启服务 |
| RuntimeCommitted | 运行组件已提交 | 检查 `bundle_sync_pending`，若为真则查看磁盘空间和写入权限 |
| AwaitingShellRestart | 需要重启原生窗口宿主 | 保存工作后执行受控重启 |
| FullyApplied | 所需更新已完成 | 无需继续操作 |
| RecoveryRequired | 当前状态无法安全地自动处理 | 保留安装包、备份和诊断信息，停止反复尝试 |

需要重启时，执行以下命令。重启会重建原生窗口，窗口位置和全屏状态可能发生变化。仅执行 `reload-ui` 只会重载界面，无法完成 Shell 重启。

```bash
"$SD" update restart-shell --wait --json
```

## 失败后如何处理

先运行只读诊断。应用未运行时，状态来自本地账本，无法据此确认后台进程的实时健康情况。

```bash
"$SD" update status --json
"$SD" update doctor --json
```

- **网络中断**：检查代理和网络连接。满足续传条件时可以复用已下载的部分。
- **磁盘写入失败**：确认应用已复制到可写位置，检查可用空间。不要直接在挂载的 DMG 内更新。
- **校验失败**：确认安装包与发布清单来自同一版本和渠道。不要跳过签名检查或手工替换应用内的组件。
- **切换延期或等待超时**：核对原事务状态。可重试的操作使用 `update retry`，只有可撤销阶段才能取消。

将下面的值替换为状态输出中的实际事务 ID，按需选择一条命令。

```bash
TX_ID="替换为实际事务 ID"
"$SD" update retry "$TX_ID" --wait --json
```

```bash
"$SD" update cancel "$TX_ID" --json
```

请求应用更新时，退出码 `0` 表示完成，`2` 表示仍需等待或后续操作，`1` 表示失败或需要恢复。只验证或只暂存时，成功仅意味着该操作已完成。

## 实现与测试

[更新引擎](../crates/snaildock-update/src/)验证发布清单、归档摘要和应用身份，并将候选版本保存到本地仓库。[Shell 协调器](../crates/snaildock-shell/src/coordinator.rs)根据运行组件、磁盘状态和交互条件安排切换。[安装器](../crates/snaildock-update/src/install.rs)负责磁盘替换、备份和启动确认。

测试时应分别检查运行组件、磁盘版本和新 Shell 的启动回执。涉及终端连续性的测试还应核对接收端实际收到的数据。更多要求见[安全与发布](release.md)。

[返回文档首页](README.md)
