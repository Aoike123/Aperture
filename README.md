# Aperture

> 像镜头光圈一样：收窄单会话的业务面，把焦平面内的原生自由度开到最大。

**Aperture**（光圈 / 口径）是一个独立于宿主 IDE 的薄核多引擎 Agent 工作台与原生桌面创作应用。它不把流程与记账负担塞进模型上下文，而是以极薄的确定性 Rust 物理核接管子进程树隔离、跨引擎会话投影、Git Worktree 交接、极简共享白板、算力经济账本与导出物红笔舞台，把完整的工程与多媒体创作空间还给原生 CLI。

## 核心公理与四条铁律

### 第一公理：缩放定理
> **缩小单会话业务面，放大单会话自由度**——管理者与工人 AI 均遵守此公理。

### 四条工程红线
1. **绝不让模型替系统记账**：禁止向模型强加画布拓扑、状态表单或系统元数据记账工具；产物发现、红笔快照、对话账本与轨迹均由程序自动记录。
2. **零运行中流程锁与门禁**：运行中途绝不设阻塞审批关卡；路径边界校验与冲突预检均为回合结束后的确定性物理检验，进度与配额仅作只读观测灯，脏写失败绝不盲目重放。
3. **100% 保留四家原生 CLI 自由**：平权托管 `pi`、`codex`、`agy`、`claude` 四大原生引擎，完整保留各家内置读写、Shell 与原生工具链。
4. **双薄 Crate 封顶 + 零业务仓侵入**：核心 `aperture`（单薄核 crate，仅依赖标准库与 `serde` / `serde_json` / `toml`）+ 极薄原生桌面壳 `aperture-desktop`（独立第二 crate，Tauri v2）；所有配置、号池、会话、白板、红笔批注、算力账本与 Worktree 租约统一收敛至 `~/.aperture/`，不在目标业务仓库写入任何隐藏状态文件。

## 核心能力矩阵（M0 → M4 全闭环）

- **四引擎槽位轮换与原生投影**：在 `pi`、`codex`、`agy`、`claude` 及多账号槽位之间支持热切换与故障自动降级，通过原生 JSONL 会话或官方钩子无缝续接前序上下文。
- **物理场地隔离与无损合流**：基于 Git Worktree + Windows Junction 零拷贝复用大型依赖目录，回合结束后执行 `allowed_paths` 边界核验、二进制补丁冲突预检与安全合流。
- **算力经济账本与脏写守卫**：自动识别配额限流与鉴权异常并维护指数退避冷却账本（支持一键手动解封）；发生磁盘脏写后失败时立即拦截自动重放，保护工作区现场。
- **极简 `#seq` 白板与便携 Skill 工作台**：按序追加的会话级共享白板、带硬熔断的 `@mention` 唤醒器，以及可视化槽位热重载（`config.toml`）与 `~/.aperture/skills/*.md` 便携技能抽屉。
- **零记账导出物舞台与导演红笔（M4 Stage）**：自动跨成员工作区发现视频、音频、图像、HTML 与文档产出物（HTTP `206` 字节范围流式寻帧），支持在视频暂停帧、图像画布或 Diff 代码行上框选红笔批注并合成 PNG 快照直达 `@member` 续聊。
- **离线 D65 暗房 UI 与原生桌面应用**：`ui/` 纯离线模块化 D65 暗房前端（零打包器、零外部 CDN），既可通过 `aperture serve` 在浏览器运行，也可编译为原生 Windows 桌面应用 `aperture-desktop.exe`（窗口退出时确定性清理回环服务与全部 Windows Job Object 子进程树）。

## 快速启动

### 1. 命令行与本地 Web 工作台（`aperture`）

```powershell
# 启动单轮或多槽位自动轮换对话
cargo run -- run --repo <repo_path> --engine auto -- "检查并优化核心模块"

# 启动本地零依赖 HTTP + SSE 控制面与离线 D65 暗房工作台（默认 http://127.0.0.1:7700）
cargo run -- serve --bind 127.0.0.1:7700 --repo <repo_path>

# Worktree 差异检视、边界预检与合流、配额状态与共享白板操作
cargo run -- wt diff <lease_id> --repo <repo_path>
cargo run -- wt merge <lease_id> --repo <repo_path> --allow src --release
cargo run -- quota list
cargo run -- board <session_id> post --from lead --wake -- "@worker 请接手实现"
```

### 2. 原生 Windows 桌面工作台（`aperture-desktop`）

```powershell
# 编译生产级原生 Windows 桌面可执行文件（desktop/target/release/aperture-desktop.exe）
cargo build --manifest-path desktop/Cargo.toml --release

# 启动桌面应用（自动绑定本机随机回环端口并打开 D65 暗房原生窗口）
.\desktop\target\release\aperture-desktop.exe --repo <repo_path>

# 无头自检模式（自动拉起内核回环控制面、核验 /api/status 并无残留停机）
.\desktop\target\release\aperture-desktop.exe --headless-smoke
```

## 文档入口

- [架构纲领与演进计划 (PLAN.md)](./PLAN.md)
