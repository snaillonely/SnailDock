# SnailDock 文档

SnailDock 是面向 Apple Silicon Mac 的编程工作台。你可以在一个项目中同时运行多个 Agent 和终端，查看改动，并在独立的 Git Worktree 中验证不同方案。

首次使用请从[安装与启动](../README.md#快速开始)开始。想让两个 Agent 分工，可以跟着[协作示例](../README.md#让两个-agent-协作完成一次修改)完成一次开发、审查和本地合入。

## 使用指南

| 我想了解 | 阅读 |
| --- | --- |
| 在终端旁查看项目文件、编辑 Markdown 或处理保存冲突 | [文档工作台](workbench.md) |
| 检查新版本、理解等待状态、重试失败的更新 | [应用更新](updates.md) |
| 切换会话、搜索提示词、打开用量统计 | [常用快捷键](../README.md#常用快捷键) |

## 开发与维护

| 我想了解 | 阅读 |
| --- | --- |
| 本地构建和运行独立的开发实例 | [从源码构建](../README.md#从源码构建) |
| 窗口、渲染、终端和后台服务如何协作 | [系统架构](architecture.md) |
| 如何移除旧架构并统一双进程升级路径 | [App + muxd 瘦身计划](app-muxd-refactor-plan.md) |
| 重构前的代码依赖和风险定位 | [热更新兼容代码审计](update-compatibility-audit.md) |
| 签名、公证、自动化检查与发布前验证 | [安全与发布](release.md) |
