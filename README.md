# SnailDock

> **Dock Every AI. Own Your Shell.** — 基于 **Rust + GPUI + Metal + POSIX PTY + SQLite WAL** 构建的 macOS 原生多 AI Coding Agent 统一工作台与编排终端。

---

## 核心特性

- **多 Agent 统一工作台**：同时托管 **Claude Code**、**Codex**、**CodeBuddy**、**Grok**、**Antigravity** 与原生 **Shell**；支持多账号隔离配置、原生历史会话 `--resume`、会话与 PTY 懒唤醒解耦、`⇧⌘F` 全局提示词检索与多窗口状态持久化。
- **GPU 终端与常驻复用守护进程 (`snaildock-muxd`)**：Metal 直接画布渲染、CJK 对齐、固定底部输入区、链接点击直达文件行号；终端进程由内嵌 `LSBackgroundOnly` 辅助应用（`SnailDockMuxd.app`）拉起的常驻 `snaildock-muxd` 托管，通过 `SDC4`（`postcard` + `lz4_flex`）二进制检查点与旧版回放兼容协议，保证 GUI 重启或热更新期间零断流。
- **实时交互矩阵与 Project Deck**：`⇧⌘M` 项目内 1–4 格实时交互矩阵（6 种布局 + 可拖拽分屏）；`⌘O` 内置虚拟滚动文件树、Unified/Split Diff、Markdown 源码+预览双栏编辑与常驻独立文件窗。
- **受管 Git Worktree 与主控编排**：支持隔离 Worktree 全生命周期（`.snaildock/worktree.toml` SHA-256 信任、同步变基、本地安全合入与清理）；内置 `SNAILDOCK_CTL_IPC` 主控编排、人工审批门控、macOS Seatbelt 只读隔离与本地 PR 评审看板。
- **异步遥测、用量看板与双外观**：L1/L2/L3 零阻塞遥测与轻量化持久化（`workspace_state.json` 单一工作区真源；`usage-index.db` 5 表 SQLite WAL 用量与提示词索引），`⇧⌘D` 用量分析大盘（基于 LiteLLM + models.dev 自动更新的 5,400+ 模型定价引擎、53 周热力图、配额监控）；支持跟随系统的明暗双套外观与 WCAG 终端对比度校正。
- **双缓冲零闪烁热更新与云端发布**：`main` 推送后由 GitHub Actions 自动递增补丁版本号并云端编译发布；客户端后台异步检测、SHA-256 校验，经 `--overlap-handoff` 实现不断会话零闪烁热切换。

---

## 快速开始

```bash
# 运行工作区全部测试
cargo test --workspace

# 开发模式启动
cargo run -p snaildock

# 打包 macOS Release 应用（dist/SnailDock.app）
./scripts/bundle_macos_app.sh release
open dist/SnailDock.app
```

> 应用数据独立存放在 `~/Library/Application Support/SnailDock/`，支持通过 `./scripts/hot_upgrade_macos.sh` 对已安装版本执行不断会话本地热升级。

---

## 模块结构

| 目录 | 说明 |
|---|---|
| `crates/snaildock-ui` | GPUI + Metal 桌面界面（`ui_kit` 原语库、工作区、终端画布、实时矩阵、Project Deck、Dashboard、编排看板） |
| `crates/snaildock-runtime` | 核心状态协调、多窗 Hub、编排 CTL 服务、Worktree 管理、Handoff 提炼与热更新客户端（`zed-reqwest`） |
| `crates/snaildock-terminal` | POSIX PTY、VT/ANSI 解析器、屏幕网格、固定底部输入栏与 `muxd` 协议（`SDC4` 二进制检查点 + 旧版回放兼容） |
| `crates/snaildock-adapters` | 5 Agent + Shell 探测、L3 Hook 注入、JSONL/SQLite/Zstd 增量遥测与配额解析 |
| `crates/snaildock-storage` | 5 表 SQLite WAL 用量索引（`usage-index.db`）与原子 JSON 持久化 |
| `crates/snaildock-platform` | macOS 原生桥接（`objc2` AppKit 多窗/多屏/全屏、`objc2-web-kit`、`tiny_http` 本地媒体服务与交接原语） |
| `crates/snaildock-sys` | 跨进程基础原语（单调时钟、原子耐久写、`flock` 建议锁、Unix IPC 重试、Bundle 签名与架构校验） |
| `crates/snaildock-domain` | 领域模型、模型名规范化、设置、基于 LiteLLM + models.dev 自动更新的 5,400+ 模型定价引擎、双语 i18n 与热更新/编排协议契约 |
| `apps/snaildock` · `snaildock-muxd` · `snaildock-hook` | 桌面主程序、常驻 PTY 复用/原子热更新守护进程、L3 Hook & `ctl` 编排 CLI |

---

## 文档

- **文档总索引**：[docs/README.md](docs/README.md)
- **三层无感热更新架构与实现**：[docs/design/01-seamless-hot-update-redesign.md](docs/design/01-seamless-hot-update-redesign.md)
