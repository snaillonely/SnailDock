<p align="center">
  <img src="assets/icons/snaildock-icon.png" width="112" alt="SnailDock">
</p>

<h1 align="center">SnailDock</h1>

<p align="center">
  <strong>为 macOS 打造的原生多 Agent 编程工作台</strong><br>
  Dock Every AI. Own Your Shell.
</p>

<p align="center">
  <a href="https://github.com/snaillonely/SnailDock/releases">下载 macOS 版</a> ·
  <a href="#快速开始">快速开始</a> ·
  <a href="#让两个-agent-协作完成一次修改">协作示例</a> ·
  <a href="#常用快捷键">快捷键</a> ·
  <a href="#从源码构建">源码构建</a> ·
  <a href="docs/README.md">文档</a>
</p>

在同一个项目里，让 **Codex** 写代码、**Claude Code** 审查改动，自己在旁边的 **Shell** 跑测试。SnailDock 把这些会话、项目文件和 Git 差异放在同一个窗口中。按 `⇧⌘M` 查看所有活跃任务，按 `⌘.` 跳到需要你处理的会话。

## 选择适合任务的工作方式

| 场景 | 在 SnailDock 中怎么做 |
| --- | --- |
| 同时跟进多个任务 | 用「多会话总览」并排操作同一项目的最多 4 个会话，拖动分隔线调整大小 |
| 比较两种实现 | 给每个方案创建独立的 Git Worktree，让两个 Agent 在不同分支上改代码 |
| 边看改动边提要求 | 把终端和文件分屏，查看 Git 差异，编辑 Markdown、代码和 JSON，或将文件窗口移到另一块屏幕 |
| 找另一个 Agent 复核 | 从开发会话发起独立审查，指定关注点，再把审查意见送回原会话验证 |
| 拆分任务并控制合入 | 通过主控编排审批派单，在本地评审看板中检查结果，决定哪些改动可以合入 |
| 找回提示词、查看用量 | 跨会话搜索提示词，按模型查看用量和费用估算，在支持的工具中查看剩余配额 |

## 快速开始

需要 **Apple Silicon Mac 和 macOS 13 或更高版本**。要使用分支隔离和本地合入，请先安装 Git。

1. **安装应用。** 在 [GitHub Releases](https://github.com/snaillonely/SnailDock/releases) 下载文件名以 `macos-arm64.dmg` 结尾的安装包，将 **SnailDock.app** 拖到「应用程序」后启动。也可以[从源码构建](#从源码构建)。
2. **连接工具。** 启动引导会检测本机的命令行工具。选择已安装的 Agent，或按引导安装并完成该工具的登录。只想用终端时，选择 Shell 即可。
3. **选择项目。** 点击「选择目录…」，选择允许 Agent 读写的项目文件夹，启动第一个会话。建议先用一个熟悉的小项目，避免直接选择整个用户主目录。
4. **发送指令。** 可以先让 Agent 介绍项目，确认它打开了正确的目录。

   > 请找出这个项目的程序入口、构建命令和测试命令。列出依据的文件路径，先不要修改文件。

点击项目行右侧的快捷启动按钮即可添加第二个会话。**两个会话在同一目录工作时，彼此能看到对方的文件改动。** 如果要让它们独立修改同一份代码，请分别创建 Worktree。

### 支持的命令行工具

| 工具 | 本机命令 | 工具 | 本机命令 |
| --- | --- | --- | --- |
| Claude Code | `claude` | Codex | `codex` |
| CodeBuddy | `codebuddy` | Grok | `grok` |
| Antigravity | `agy` | Shell | `zsh` |

SnailDock 使用本机 CLI 和对应账号。在「设置 → Agents」中可以检查工具连接、配置 Hook 和管理账号。支持多账号的工具可分别指定配置目录与命令别名。Antigravity 仅支持一个活跃配置。历史会话恢复、用量和配额信息取决于各工具提供的数据。

## 让两个 Agent 协作完成一次修改

假设你正调试一个问题，主目录里还有未提交的改动。现在要给搜索框加上键盘导航，可以把新任务交给单独的工作目录。

### 1. 开一个隔离会话

右键 Git 项目，选择「新建隔离 Worktree 会话」，启动 Codex。主目录里未提交的改动会留在原处。

> 为搜索结果增加上下方向键导航和回车选择。请处理空列表、首尾边界和中文输入法组词，完成后列出改动文件和实际运行过的测试。

### 2. 在同一份代码上验证

从该会话的菜单选择「在此 Worktree 打开共享 Shell」。先确认工作目录和改动范围，再运行项目的测试命令。

```bash
pwd
git status --short
git diff --stat
```

按 `⌘D` 并排查看文件和终端。若你和 Agent 同时编辑了一个文件，保存前先对比磁盘版本和草稿。详见[文档工作台](docs/workbench.md)。

### 3. 发起独立审查

右键开发会话，选择「发起审查」，指定 Claude Code。给出一个容易遗漏的边界条件，让审查意见可以直接验证。

> 请检查回车事件。用户按回车确认中文输入法候选词时，会不会同时打开搜索结果？请给出复现步骤、对应代码位置和建议补充的测试。

点击「回传至原会话验证」，让 Codex 在原有上下文中复现问题并补测试。修正后，在共享 Shell 中复跑测试。

### 4. 决定如何合入

打开「本地合入」检查合入条件。想保留分支上的提交且可以快进时，选择 Fast-Forward。想把本次修改整理为一个提交时，选择 Squash。合入后可以保留或清理 Worktree。**本地合入不会自动推送到远端。**

## 常用快捷键

| 快捷键 | 操作 | 快捷键 | 操作 |
| --- | --- | --- | --- |
| `⌘K` | 命令面板 | `⌘,` | 设置 |
| `⌘N` | 新建终端会话 | `⇧⌘T` | 重新打开已关闭的会话 |
| `⇧⌘M` | 多会话总览 | `⌥⌘` + 方向键 | 移动分格焦点 |
| `⌘.` | 跳到待处理会话 | `⌘1` – `⌘9` | 切换项目内会话 |
| `⌘O` | 项目文件与变更 | `⇧⌘O` | 独立文件窗口 |
| `⌘D` | 文件与 Agent 分屏 | `⌘F` | 终端内查找 |
| `⌘L` | 历史提示词 | `⇧⌘F` | 全局搜索提示词 |
| `⇧⌘D` | 用量统计 | `⌘B` | 显示或隐藏侧边栏 |

## 常见问题

**升级或重启应用会中断正在运行的命令吗？**

SnailDock 使用 Rust、GPUI 和 Metal 构建，采用 `App + muxd` 双进程架构。应用主进程直接在进程内负责原生窗口与界面渲染，独立守护进程 `muxd` 托管终端会话；升级时新版在后台完成预热再原位接管窗口，运行中的终端和 Agent 任务保持不断连。主动关闭正在执行任务的会话仍会结束对应命令。详见[系统架构](docs/architecture.md)。

**项目数据和账号信息保存在哪里？**

正式版将工作区状态、设置及用量和提示词索引保存在 `~/Library/Application Support/SnailDock/`。各 Agent 的认证、网络请求和服务端数据处理取决于对应 CLI 及其配置。分享日志或提交问题前，请移除提示词、项目路径和凭据。

**怎样检查更新？**

应用安装在标准位置时，可以直接运行应用包内的 CLI，无需修改 `PATH`。

```bash
SD="/Applications/SnailDock.app/Contents/MacOS/snaildock"
"$SD" update check --json
"$SD" update status --json
```

如果提示等待交互安全点（`WaitingSafe`），请先完成当前输入、原生弹窗或文件保存。遇到更新失败时，保留事务 ID，参阅[应用更新](docs/updates.md)了解准备、应用、重试和诊断命令。

## 从源码构建

准备 Git、Python 3、Rust 稳定工具链和包含 Metal 编译工具的 Xcode。以下示例使用 rustup 管理 Rust 目标平台。

```bash
git clone https://github.com/snaillonely/SnailDock.git
cd SnailDock
rustup target add aarch64-apple-darwin
./scripts/hot_upgrade_macos.sh --wait
```

脚本会编译、使用本机 `Developer ID Application` 签名打包，并通过统一热更新引擎直接升级 `/Applications/SnailDock.app`（保留窗口状态、草稿及运行中的 `muxd` 终端会话，体验与联网升级一致）。

若没有 Developer ID Application 证书，或需要并行隔离测试，可通过 `--profile <slug>` 安装独立的 **SnailDock Dev** 实例（`debug` 模式支持临时签名）。

<details>
<summary>开发实例与测试命令</summary>

```bash
# 只验证并暂存候选包，不立即切换激活
./scripts/hot_upgrade_macos.sh --stage-only

# 给并行开发的工作树指定独立隔离实例（无证书时可用 debug）
./scripts/hot_upgrade_macos.sh debug --profile search --wait

# 检查整个 Rust 工作区所有目标
cargo check --workspace --all-targets --locked
```

跨进程测试需要预先构建辅助程序，并允许创建本地 Unix Socket。完整命令和发布检查见[安全与发布](docs/release.md)。

</details>

## 参与开发

| 如果你想修改 | 可以从这里开始 |
| --- | --- |
| Agent 探测、账号、会话和用量 | [adapters](crates/snaildock-adapters) · [runtime](crates/snaildock-runtime) · [storage](crates/snaildock-storage) |
| 工作台、窗口与渲染 | [snaildock](apps/snaildock) · [ui](crates/snaildock-ui) · [platform](crates/snaildock-platform) |
| 文档编辑与预览 | [document](crates/snaildock-document) · [code](crates/snaildock-code) · [markdown](crates/snaildock-markdown) |
| 终端与 Hook 工具 | [terminal](crates/snaildock-terminal) · [muxd](apps/snaildock-muxd) · [hook](apps/snaildock-hook) |
| 命令行、升级与安装 | [snaildock](apps/snaildock) · [update](crates/snaildock-update) · [scripts](scripts) |

在 [GitHub Issues](https://github.com/snaillonely/SnailDock/issues) 反馈问题时，请附上 macOS 版本、使用的 Agent、最小复现步骤和预期结果。如果涉及凭据或其他敏感数据，请勿在公开问题中粘贴原始内容。

[文档首页](docs/README.md) · [系统架构](docs/architecture.md) · [文档工作台](docs/workbench.md) · [应用更新](docs/updates.md) · [安全与发布](docs/release.md)
