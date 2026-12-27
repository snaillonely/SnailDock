# 安全与发布

本文供构建和发布 macOS 应用的维护者使用。日常开发请使用[独立开发实例](../README.md#从源码构建)。正式发布使用受保护的签名环境，开发实例有独立的应用标识、数据目录和信任配置。

## 本地验证

在 Apple Silicon Mac 上准备 Rust、Python 3、Git 和 Xcode。在仓库根目录执行下列命令，先构建跨进程测试需要的可执行文件。

```bash
set -e
cargo check --locked --workspace
cargo build --locked -p snaildock -p snaildock-muxd -p snaildock-cored -p snaildock-hook
cargo test --locked -p snaildock-update -p snaildock-shell -p snaildock-muxd -p snaildock-cored -- --test-threads=1
for script in scripts/*.sh; do bash -n "$script"; done
```

跨进程测试需要本地套接字、临时 PTY 和 macOS 磁盘映像工具。故障注入和安装替换测试请使用独立安装根、测试账号和临时数据目录，避免影响日常工作会话。

## 发布流程

[macOS 发布工作流](../.github/workflows/release-macos.yml) 将版本分配、构建、签名和发布分开执行。

1. **确定发布来源。** 核对受保护分支、目标提交、版本号和构建号。禁止覆盖已经公开的标签及其资产。
2. **编译与测试。** 在没有正式签名凭据的环境中构建 arm64 程序，记录构建产物摘要。签名前核对提交身份和摘要。
3. **签名与公证。** 使用 Developer ID 签署辅助程序及主应用，启用 Hardened Runtime。对应用和最终 DMG 完成公证与票据验证，挂载后复核应用内容。用 Ed25519 签署绑定最终归档摘要的发布清单。
4. **回读与发布。** 上传 DMG 和 `snaildock-release.json` 到草稿，重新下载并验证。核对升级测试结果、目标提交和版本顺序后再公开发布。

维护入口包括[应用打包](../scripts/bundle_macos_app.sh)、[清单签名](../scripts/sign_release_envelope.py)和[发布检查](../scripts/release_gate_macos.sh)。

## 发布前检查

| 范围 | 核对内容 |
| --- | --- |
| 分支与权限 | 保护主分支，审查发布脚本与工作流变更。为 `release` 环境配置允许的分支和审批人，限制写权限 |
| 凭据 | 私钥、证书密码和公证密钥仅提供给必要步骤。日志、缓存和公开附件中不得包含凭据或未脱敏路径 |
| 仓库与资源 | 核对拟公开的提交身份、许可范围、依赖及资源再分发条件。查看[字体声明](../assets/fonts/LICENSES.md)和[图标声明](../assets/icons/LICENSES.md) |
| 敏感信息 | 检查[安全扫描工作流](../.github/workflows/security-scan.yml)与[仓库扫描工具](../scripts/scan_repo_secrets.py)的覆盖范围，确认分支和标签均已纳入核查 |
| 安装与恢复 | 在隔离环境检查首次安装、升级、磁盘空间不足、权限不足、启动失败和回滚。确认备份可用，健康确认后清理能收敛 |
| 用户体验 | 实机验证中文输入、保存冲突、连续终端输出、多显示器、全屏与分屏。分别记录交互延迟、画面恢复和业务恢复 |
| 网络 | 在限速、延迟和断连条件下核对续传、最终归档摘要与缓存复用 |

存在可用的兼容归档时，使用实际发布过的应用验证升级，分别记录候选暂存、运行时切换、磁盘安装和启动确认。需要重启的场景必须检查新进程身份和健康回执。没有兼容归档时，单独记录首次安装结果，并标明跨版本验证范围。

## 发现敏感信息时

停止传播相关内容。私下向维护者说明受影响的文件、构建步骤和凭据类型，使用脱敏证据。由授权人员撤销或轮换受影响的凭据，再核查访问记录、日志、缓存和附件。仅删除文件无法使已经公开的密钥失效。

[返回文档首页](README.md)
