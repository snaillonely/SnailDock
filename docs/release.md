# 安全与发布

本文供构建和发布 macOS 应用的维护者使用。日常开发请使用[独立开发实例](../README.md#从源码构建)。正式发布使用受保护的签名环境，开发实例有独立的应用标识、数据目录和信任配置。

## 本地验证

在 Apple Silicon Mac 上准备 Rust、Python 3、Git 和 Xcode。在仓库根目录执行下列命令，构建双进程架构发布的 3 个可执行文件（`snaildock`、`snaildock-muxd`、`snaildock-hook`）并运行回归测试：

```bash
set -e
cargo check --workspace --all-targets --locked
cargo build --locked -p snaildock -p snaildock-muxd -p snaildock-hook
cargo test --workspace --locked -- --test-threads=1
for script in scripts/*.sh; do bash -n "$script"; done
python3 -B -m py_compile scripts/*.py
```

跨进程测试需要本地套接字、临时 PTY 和 macOS 磁盘映像工具。故障注入、双窗口接力与安装替换测试请使用独立安装根、隔离 `--profile <slug>` 和临时数据目录，避免影响正式安装的 SnailDock 与日常工作会话。

## 发布流程

[macOS 发布工作流](../.github/workflows/release-macos.yml) 将版本分配、构建、签名和发布分开执行。正式应用包仅包含主程序 `Contents/MacOS/snaildock`、命令行工具 `Contents/MacOS/snaildock-hook` 以及内嵌后台终端服务 `Contents/Helpers/SnailDockMuxd.app`。

1. **确定发布来源。** 核对受保护分支、目标提交、版本号和单调递增构建号。禁止覆盖已经公开的标签及其资产。
2. **编译与测试。** 在没有正式签名凭据的只读环境中构建 arm64 程序，记录 3 个发布二进制文件的 SHA-256 摘要清单。签名前核对提交身份和二进制摘要。
3. **签名与公证。** 使用 Developer ID 签署 `SnailDockMuxd.app`、`snaildock-hook` 及主应用 `SnailDock.app`，启用 Hardened Runtime。对应用和最终 DMG 完成公证与票据验证，只读挂载后复核应用目录树、三组件（`app`、`muxd`、`hook`）协议和 `--release-info`。在清除临时 Apple 签名钥匙串后，用独立脚本以 Ed25519 签署绑定最终归档摘要的 `snaildock-release.json`（`snaildock-release-envelope-v2`，schema `2`）。
4. **回读、隔离升级门禁与原子发布。** 上传 DMG 和 `snaildock-release.json` 到草稿，重新下载并验证签名。通过 `verify-isolated-upgrade` 使用本次构建产物在隔离目录执行模拟在线发现、暂存、`App A -> App B` 换盘、`muxd` 存活与单次有界 LKG 故障回退演练（无图形 CI 环境如实标记 `full_upgrade_verified=false`，不将无头演练伪报为真实窗口接力）。`publish-atomic --require-upgrade-gate` 核对草稿回读、隔离升级门禁、目标提交与单调构建号通过后，才原子公开发布。

维护入口包括[应用打包](../scripts/bundle_macos_app.sh)、[清单签名](../scripts/sign_release_envelope.py)和[发布检查](../scripts/release_gate_macos.sh)。

## 发布前检查

| 范围 | 核对内容 |
| --- | --- |
| 分支与权限 | 保护主分支，审查发布脚本与工作流变更。为 `release` 环境配置允许的分支和审批人，限制写权限 |
| 凭据 | 私钥、证书密码和公证密钥仅提供给必要步骤。日志、缓存和公开附件中不得包含凭据或未脱敏路径 |
| 仓库与资源 | 核对拟公开的提交身份、许可范围、依赖及资源再分发条件。查看[字体声明](../assets/fonts/LICENSES.md)和[图标声明](../assets/icons/LICENSES.md) |
| 敏感信息 | 检查[安全扫描工作流](../.github/workflows/security-scan.yml)与[仓库扫描工具](../scripts/scan_repo_secrets.py)的覆盖范围，确认分支和标签均已纳入核查 |
| 安装与恢复 | 在隔离环境检查首次安装、双窗口接力升级、磁盘空间不足、权限不足、待命预热崩溃和有界 LKG 回滚。确认备份可用，启动回执确认后清理能收敛 |
| 用户体验 | 实机验证普通窗口 P95 ≤ 100 ms、前台全屏 ≤ 1 秒且最多一次动画、后台静默不抢焦点、中文输入、未保存草稿、连续 PTY 输出与离线 Hook 持久队列恢复 |
| 网络 | 在限速、延迟和断连条件下核对续传、最终归档摘要与缓存复用 |

正式发布仅接受当前双进程架构的三组件 `v2` 清单，不再依赖下载历史归档旧包进行跨代兼容演练。真实窗口与全屏接力性能需在具备 macOS WindowServer 的实机隔离实例上完成专项验收并记录完整统计指标。

## 发现敏感信息时

停止传播相关内容。私下向维护者说明受影响的文件、构建步骤和凭据类型，使用脱敏证据。由授权人员撤销或轮换受影响的凭据，再核查访问记录、日志、缓存和附件。仅删除文件无法使已经公开的密钥失效。

[返回文档首页](README.md)
