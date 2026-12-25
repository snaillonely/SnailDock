# SnailDock 文档中心 (`docs/`)

> 本文档中心维护**活跃架构设计与实施规范**，确保主干目录仅保留与当前代码一致的权威文档。

---

## 目录分类

| 目录 | 用途 | 状态 |
|---|---|---|
| [docs/design/](./design/) | **核心架构设计与实施规范**：三层无感热更新架构、原生文档工作台实施规范与验收追踪 | 活跃维护 |

---

## 活跃核心文档索引

- [01-seamless-hot-update-redesign.md](./design/01-seamless-hot-update-redesign.md) — **三层热更新架构与故障恢复**，涵盖发布验签、升级分级、后台服务与界面交接、版本提交、回滚和验收。
- [02-markdown-preview-refactor.md](./design/02-markdown-preview-refactor.md) — **Markdown 原生预览现状审查**（历史基线，已复现案例纳入 05 号实施规范）。
- [03-native-markdown-module-design.md](./design/03-native-markdown-module-design.md) — Markdown 原生设计（历史设计草案，实施已由 05 号统一规范取代）。
- [04-native-code-preview-design.md](./design/04-native-code-preview-design.md) — 代码阅读器原生设计（历史设计草案，实施已由 05 号统一规范取代）。
- [05-unified-native-document-workbench-implementation.md](./design/05-unified-native-document-workbench-implementation.md) — **Markdown + 代码 + JSON 原生文档工作台：唯一重构实施规范**（2026-12-25 P0 主体已落地并附实测证据、依赖许可证表、Release 基准与阻塞缺口说明）。
- [06-native-document-workbench-review.md](./design/06-native-document-workbench-review.md) — **原生文档工作台架构评审与验收追踪矩阵**（已采纳核心决策，同步记录 Spike-01–09 与 DOC/CODE/JSON/MD/MATH/DIAGRAM/LSP/HOT 逐项实测状态）。

---

## 工程与发布纪律

1. **按功能点原子提交**：完成最小闭环改动后，先跑通相关 `cargo test --workspace` 且改动 crate 零新增编译警告（`RUSTFLAGS="-D warnings"`）。
2. **向后兼容演进**：以 `workspace_state.json` 作为工作区唯一持久真源，保持 `usage-index.db`（5 表 SQLite WAL）、`settings.json`、`session_worktrees.json`、`trusted_worktree_configs.json`、`orchestration_runs.json`、`directories.json`、`ctl_identities.json` 以及 `<data_dir>/themes/<theme-id>.json` 主题局部覆盖的向后兼容与原子落盘。
3. **版本号管理**：本地 `commit` 不再自动递增版本号；代码推送至 GitHub `main` 分支后，由 [.github/workflows/release-macos.yml](../.github/workflows/release-macos.yml) 自动将补丁版本号 `+1`（同步更新 `Cargo.toml`/`Cargo.lock` 并提交回 `main`）后再触发云端 macOS 编译、Ed25519 签名（`latest-v2.json.sig`）与 Release 发布（如推送中已手动改过版本号则尊重手动版本，不重复递增）。
