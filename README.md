# Aperture

> 像镜头光圈一样：收窄单会话的业务面，把焦平面内的原生自由度开到最大。

**Aperture**（光圈 / 口径）是一个从零搭建的薄核多引擎 Agent 工作台。它不把规则与流程锁死在模型脑中，而是用极薄的确定性 Rust 底座接管进程隔离、Worktree 交接、共享白板与算力经济账本，把执行空间完整还给原生 CLI。

## 核心架构特征

1. **缩放定理优先**：缩小单会话业务面，放大单会话自由度——管理者与工人 AI 均遵守此公理，绝不让模型替系统记账或撞流程门禁。
2. **薄 Rust 物理底座**：Rust 内核严格控制在 1–2 个 crate 封顶，只处理进程树托管、事件流归一化、Git Worktree + Junction、极简白板与算力账本；Skills 与外部视口完全位于 Rust 编译圈之外。
3. **载体渐进，不预先锁死**：先通过薄 CLI 验证原生多引擎底座，再自然长出本地 HTTP + SSE 控制面与轻量交互壳；未来可按需套极薄 Tauri v2 壳，内核零返工。

## 与既有项目的关系

Aperture 是一次**零历史包袱的全新起步**：
- 不继承 `Meridian` / `video-workbench` 的重型门禁（`gates.json`、`Stale Ripple`）、MCP 血缘图谱记账或强制分层 Schema。
- 仅在对应里程碑按需参考既有实验中的单个成熟零件（`Traceleaf` 的初心、`agy-hub` 的 Worktree/白板/算力池、`Meridian` 的进程树清理与暗房 Token、`video-workbench` 的逐帧导演红笔视口）。
- 运行时与账号配置全数收敛到电脑级 `~/.aperture/`，对业务代码仓零侵入。

## 文档入口

- [开发计划 (PLAN.md)](./PLAN.md)
