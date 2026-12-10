# Aperture 开发计划（从零搭建版）

## 1. 定位与核心取舍

**Aperture** 是一个独立于宿主 IDE 的薄核多引擎 Agent 工作台，计划从零逐步搭建：

- **载体形态暂不锁死**：不在第 0 天重造 Tauri + 14 个 crate 的庞大空壳。先从单 Rust crate + 极简 CLI 验证原生底座，再延展出本地 HTTP + SSE 控制面与轻量交互界面；后续如需桌面独立窗口，可随时在外围套一层极薄的 Tauri v2 壳，内核无需重写。
- **M1 首要闭环定为「多 CLI 轮换框架与多引擎原生壳」**：首期优先接入 **`pi`（Pi CLI）**、**`codex`（Codex CLI）**、**`agy`（Antigravity CLI）** 三家引擎，确保任一引擎在单独使用时都完整保留对应的原生自由度；其中显式指定 **`pi` CLI** 作为干净的 API 协议接入引擎（复用其干净的多 Provider API 协议、内置工具循环、JSON/RPC 流式输出与 `--agent-dir` / `--session-dir` 隔离能力，避免 Aperture 重复造一套原始 LLM HTTP/工具循环）；做到流式输出、取消、续聊与原生终端同等流畅。**Claude / DSH** 待账号就绪后通过同一 `EngineAdapter` trait 零侵入接入，不阻塞 M0–M1 主线；随后再叠加算力经济调度、Worktree 协作白板与可插拔外部视口。
- **零历史包袱**：彻底放弃此前在 `video-workbench` 与重型规划中验证失败的「门禁状态机」「MCP 血缘连线」「强绑 Remotion 分层 Schema」与「工具解锁牢笼」。

---

## 2. 第一公理：缩放定理与四条红线

### 第一公理：缩放定理（Scaling Law for Agent Harnesses）

> **缩小单会话的业务面，放大单会话的自由度——无论是管理者 AI 还是工人 AI 都要遵守。**

- **业务面窄**：每次会话只聚焦一个清晰边界（一个模块、一段职责、一个独立创作空间），避免多轮对话、派单状态、系统账本混杂在同一上下文中导致幻觉或轮询卡死。
- **自由度大**：一旦划清边界，会话内部完全信任模型的原生能力（原生读写文件、执行 Shell、调用测试、自由选择创作工具链），绝不通过冗长规则或中间门禁束缚模型。

### 四条工程红线

1. **绝不让模型替系统记账**
   - 禁止通过 MCP 工具要求模型维护画布节点、血缘连线、`spec-card.json` 结构化修订表单或状态机字段。所有产物归属、时间戳与版本关系由程序从文件系统与调度上下文自动记录。
2. **零运行中流程锁与门禁**
   - 禁止再造 `gates.json`、`ready_to_advance`、`Stale Ripple` 阻塞或 `Detour` 强退状态机。人类或 UI 需要进度感时，只提供**只读观测灯**（如最后改动时间、导出状态），绝不在运行中拦住模型。
3. **100% 保留原生 CLI 自由**
   - 不替换原生文件读写与 Shell 工具，不做 `catalog → open` 这类工具解锁牢笼。Aperture 提供给会话的额外工具纯粹是增量「手脚与眼睛」（如看白板、帧截图、独立音频/图片命令行），绝不剥夺原生能力。
4. **薄 Rust 底座 + 零业务仓侵入**
   - Rust 代码严格控制在 **1–2 个 crate 封顶**，只承载确定性物理基础设施；UI、纯文本 Skill 与外部领域视口全部在 Rust 编译圈之外。
   - 所有配置、账号池、白板日志、Worktree 与会话索引统一存放在电脑级 `~/.aperture/`，绝不在业务代码仓库根目录生成隐藏状态文件。

---

## 3. 极简三层架构

| 层级 | 职责边界 | 技术形态 |
| :--- | :--- | :--- |
| **Layer 1：Rust 薄物理核（`aperture-core`）** | 原生 CLI 子进程拉起与 Windows 进程树可靠取消、多引擎事件流归一化、独立 `HOME`/凭据注入、Git Worktree + Junction 隔离与预检合流、极简持久化共享白板、实时算力经济账本 | 1–2 个 Rust crate（不塞业务 Prompt 模板与创意框架） |
| **Layer 2：渐进式交互壳（载体解耦）** | M0 为直接验证内核的薄 CLI；M1 暴露约 10–15 个粗粒度 HTTP + SSE 端点（如 `session/create`、`turn/send`、`turn/cancel`、`board/read`、`quota/status`、`worktree/merge`）；后续可接轻前端或套极薄 Tauri v2 壳 | 本地 HTTP + SSE daemon + 按需前端（载体随时可换） |
| **Layer 3：无牢笼扩展面（Rust 编译圈之外）** | 会话级按需挂载的单份纯文本专业 Skill；可插拔外部观测/导演红笔视口（Code Diff、浏览器预览、未来 Vibe Motion 统一导出物舞台） | `~/.aperture/skills/*.md` + 独立外部视口适配器 |

---

## 4. 从零逐步搭建路线（M0 → M4）

### M0 — 地基底座与单引擎原生跑通（验证极薄底座）

- **窄目标**：先落定引擎无关的「场地 + 人手槽位 + 场次」物理地基，再证明 Rust 底座能够无损托管一个原生 CLI 引擎，体验不输直接在终端裸跑。
- **最小模块清单**：
  - **M0a 物理地基（先于模型适配器落盘）**：
    - 单一 Rust crate（`aperture-core` + `bin/aperture` 极薄命令行入口，零外部依赖）。
    - **`SharedWorkspace` + `WorktreeLease`**：项目级公共继承基座（Windows Junction 零拷贝复用 `node_modules`/`.venv`、独立拷贝 `.env`/`.env.local`、共享 `CARGO_TARGET_DIR`）+ 默认 `--detach` 独占 Worktree 分配（可选 `--include-dirty` 脏工作区快照）与先卸载 Junction 再销毁租约的安全清理。
    - **`Session` / `Member` / `EngineSwitcher` / `LaunchContext`**：会话级懒创建 `board.jsonl` 通信白板槽位、`Member` 多引擎原生 `session_id` 映射表、位于 `Member` 与适配器之间的 `EngineSwitcher` 切换预留接口，以及统一启动契约 `LaunchContext`。
  - **M0b 单引擎托管与进程树取消**：
    - 在 `LaunchContext` 之上接入 1 个原生 CLI（优先 `pi` 或 `codex`，推荐先以 `pi -p --mode json` 验证）：环境变量与独立目录注入、JSONL 流式解析、Windows Job Object（`KILL_ON_JOB_CLOSE`）托管整棵进程树（覆盖 `.cmd` 封装链如 `pi.cmd` -> 子运行时进程，确保强杀取消后系统无残留孤儿进程）、`session_id` / `thread_id` 原生续聊。
- **硬验收标准**：
  - 地基端到端测试验证 Worktree 分配/安全回收（主仓依赖零误删）、干净 `HEAD` 与 `--include-dirty`、同 Worktree 多引擎切换保活；随后 `aperture run` 启动单引擎完成真实代码修改，`Ctrl+C` 或超时取消零孤儿进程且可原生续聊。
- **本阶段明确不做**：不做 GUI、不做多引擎并发派单、不做数据库、不做自动轮询门禁。

### M1 — 多 CLI 轮换框架与原生壳成立（首要核心里程碑）

- **窄目标**：基于 M0 的 `EngineSwitcher` 与 `LaunchContext` 地基，打通多 CLI 轮换框架与多引擎平权接入，在保证单引擎独立使用时获得完整原生自由度的前提下，实现干净隔离、热切换与可观测输出。
- **最小模块清单**：
  - 抽象极简 `EngineAdapter` trait，首期平权接入 **`pi`（作为干净的 API 协议接入引擎）**、**`codex`**、**`agy`（Antigravity CLI）**；**Claude / DSH** 预留为后续可插拔适配器，待账号就绪后零侵入接入。
  - **多 CLI 轮换与独立自由度保障**：将 `EngineSwitcher` 从静态选择扩展为在 `pi` / `codex` / `agy`（以及 `pi` 内部多 API Provider/模型）之间的轻量轮换与失败降级，确保切换引擎时原地复用同一 `WorktreeLease` 并通过同会话 `board.jsonl` 交接；同时保证单引擎独立使用时原生工具链、Prompt 语义与 CLI 参数完整透传，绝不阉割或锁死能力。
  - 独立 `HOME` / 配置目录 / 凭据隔离与参数透传，保证各引擎原生工具链完整保留。
  - 统一事件流模型（思考增量、文本增量、工具调用、命令行输出、状态结束/错误）。
  - 极薄本地 HTTP + SSE 服务（10–15 个粗粒度接口）与最小可用交互壳，支持同工作区下热切引擎与会话切换/恢复。
- **硬验收标准**：
  - 在同一业务仓库中分别使用 `pi`、`codex`、`agy` 跑通带思考链与工具调用的多轮任务，验证单引擎独立跑通与多 CLI 无缝轮换；切换引擎或重启服务后可从 `~/.aperture/` 无损恢复历史会话。
- **本阶段明确不做**：不做多智能体自动派单、不做 Worktree 并发、不做复杂配置表单与门禁。

### M2 — 算力经济账本与 Worktree 预检合流

- **窄目标**：把「什么时候用哪家便宜够用模型」与「并行修改回流主仓绝不互相踩踏」做成确定性程序能力，不靠提示词赌模型自觉。
- **最小模块清单**：
  - **算力经济账本（接入 `EngineSwitcher`）**：读取各引擎账号配额与消耗速率（优先覆盖 `pi` 多 Provider API 配置/密钥池、`codex` 多账号池与 `agy usage` 配额状态，识别 0 账号与高峰 2x、不可用时程序级自动降级/轮换；后续账号就绪后可扩展接入 DSH / Claude 池）。
  - **Worktree 越界校验与预检合流**：在 M0 `WorktreeLease` 物理隔离之上，补齐 `allowed_paths` 事后越界核验、冲突预检与安全合流回主工作区。
- **硬验收标准**：
  - 主账号配额耗尽或未配置时自动按策略切换备选池/引擎；两个独立改动在各自 Worktree 并发执行后，经预检合流无冲突回到主工作区，越界修改被程序精确拦截并给出清晰报告。
- **本阶段明确不做**：不把算力选型与路径边界写成大段强制说教规则注入模型上下文。

### M3 — `/swarm` 式极简白板与管理者/工人协作

- **窄目标**：落地受 `/swarm` 启发的多智能体轻协作，实现「产品/项目边界清晰、用户直达任意节点、工人高自由度并行」。
- **最小模块清单**：
  - **极简持久化白板**：按 `#seq` 追加的共享消息板；对工人仅暴露受限工具（`board_read`、`board_post`），工人永远拿不到派发工具（`dispatch`），物理防深嵌套失控（默认最大深度 1）。
  - **异步唤醒与协议隔离**：支持 `@mention` 自动触发目标会话 `resume` 唤醒；协议上下文与人类可见对话通过 `display_prompt` 彻底分离，UI 对话气泡保持干净。
  - **单份专业 Skill 挂载**：按会话角色从 `~/.aperture/skills/` 按需注入单份纯文本 Skill；人类用户在交互壳中既可对管理者对话，也可直接点击直达任一工人/项目经理会话纠偏，无需产品当传话筒。
- **硬验收标准**：
  - 由管理者拆出 2–3 个窄业务面任务，交由不同引擎/经济档位的工人并行在不同 Worktree 完成并落回白板交接，经合流后通过一次真实验证；全程无阻塞审批门、无死循环轮询。
- **本阶段明确不做**：不强制三层固定公司制审批流，不默认放开无限层递归套娃。

### M4 — 可插拔外部视口与 Vibe Motion 统一导出物画布

- **窄目标**：以「创作空间自由 + 统一导出物协调」的零牢笼方式，扩展到代码以外的视觉/动效/多媒体场景。
- **最小模块清单**：
  - **外部视口协议**：视口只做展示与人类导演红笔回传，支持代码 Diff、浏览器实时预览，以及通用多媒体暗房舞台。
  - **统一导出物机制**：每个隔离创作会话可自由选择最擅长的工具链（原生 HTML/Canvas/SVG、FFmpeg、Manim、Remotion 或任意 CLI），程序仅采集各创作空间产出的统一最终导出物（MP4 / 音频片段）并自动记录来源路径与版本。
  - **逐帧导演红笔**：支持在舞台暂停任意帧/时间戳，圈画或文字批注后直接注入对应创作空间的续聊上下文，支持确定性最终合流导出。
- **硬验收标准**：
  - 两个不同创作空间分别用完全不同的自由技术栈产出两段动效片段，无需模型手动调用任何画布连线工具即自动汇聚到舞台时间线；人类对其中一帧划红笔批注后，对应会话直接改出新版导出物并覆盖预览。
- **本阶段明确不做**：绝不让模型维护画布血缘拓扑，绝不强行规定底层动效框架或 JSON 分层格式。

---

## 5. 首期三引擎协议基线与本机环境核验

### 本机环境实测基线

- **基础工具链**：`rustc 1.100.1`、`cargo 1.100.1`、`git`（默认分支 `master`），`node` / `npm` / `pnpm` 可用。
- **首期三引擎实测就绪**：`pi`（`1.9.0`）、`codex`（`codex-cli 0.169.0`）、`agy`（`1.5.27`）均已在本地安装并通过 CLI 实测。

### 引擎接入矩阵（Tier-1 首期优先 / Tier-2 预留）

| 引擎 | 实测版本与形态 | 核心定位 | 协议与输入输出 | 会话与目录隔离 | 模型/配额与控制参数 | 原生工具链保留 |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **`pi`** | `1.9.0`（`pi.cmd`） | **干净的 API 协议引擎**（统一承载 OpenAI / DeepSeek / Gemini / OpenRouter / Qwen / Moonshot / ZAI / MiniMax / Anthropic 等 API 模型） | `pi -p --mode json`（单轮流式 JSONL）或 `pi --mode rpc`（常驻 RPC） | `--session-id` / `--session`、`--session-dir`（`PI_CODING_AGENT_SESSION_DIR`）、`--agent-dir`（`PI_CODING_AGENT_DIR`） | `--provider`、`--model <provider/id[:thinking]>`、`--thinking`、各 Provider API Key 环境变量 | 完整保留内置 `read` / `edit` / `write` / `powershell` / `bash`（及可选 `grep`/`find`/`ls`）与 `--skill` |
| **`codex`** | `codex-cli 0.169.0`（`codex.exe`） | OpenAI Codex 原生 CLI | `codex exec --json`（支持 stdin `-` 传 Prompt） | `codex exec resume <id> --json` / `fork`、`CODEX_HOME`、`-p/--profile`、`-C/--cd` | `-m/--model`、`-s/--sandbox`、`--approve-for-me`、`--skip-git-repo-check` | 完整保留原生 Codex 沙箱/命令执行与文件工具链 |
| **`agy`** | `1.5.27`（`agy.exe`） | Antigravity 原生 CLI | `agy -p --output-format stream-json`（亦支持 `--input-format stream-json` NDJSON 多轮流式与 `agy acp`） | `-r/--resume/--conversation <id>`、`--settings`、`--add-dir` | `--model`、`--effort`、`--mode`、`agy models`、`agy usage` | 完整保留原生 Antigravity 工具链、MCP 与插件体系 |
| **`claude / dsh`** | 暂缓（Tier-2 预留） | 后续账号就绪后以同一 `EngineAdapter` trait 零侵入接入 | — | — | — | — |

### Windows 底座前置注意事项

1. **`pi.cmd` 进程树清理**：`pi` 在 Windows 下是 `.cmd` 封装脚本（位于 `C:\Users\LAPTOP\.pi\agent\bin\pi.cmd`），M0 起必须用 Windows Job Object（`KILL_ON_JOB_CLOSE`）托管整棵进程树，防止强杀后残留子进程。
2. **Prompt 传递防转义失真**：避免直接拼接长命令行参数穿过 `.cmd` 壳，优先采用 stdin / `--` / RPC / NDJSON 协议传递 Prompt。
3. **可执行文件路径显式可配**：三家 CLI 分布在独立用户目录（`~/.pi/agent/bin`、`nvm\.nodejs`、`AppData\Local\agy\bin`），`~/.aperture/config.toml` 需同时支持 PATH 自动探测与绝对路径覆盖。

---

## 6. 电脑级运行态目录规划（`~/.aperture/`）

业务仓库始终保持干净，Aperture 所有电脑级运行态集中在用户主目录 `~/.aperture/`：

```text
~/.aperture/
  config.toml                          # 引擎路径、默认算力策略、安全与超时参数
  workspaces/<project_id>.toml         # 项目级 SharedWorkspace 公共继承规则
  accounts/<engine>/<profile>/         # 各引擎多账号/号池状态与隔离 HOME（默认档案名 default，仅多账号隔离时创建）
  sessions/<session_id>/
    session.toml                       # 顶层任务会话索引、成员槽位、active_engine 与原生 ID 映射
    board.jsonl                        # 会话级共享通信白板追加日志（按需懒创建）
    native/<engine>/                   # 各引擎在该会话下的原生续聊文件（随会话一并归档）
  worktrees/<project_id>/
    <lease_id>/                        # 独占分离 HEAD Git Worktree（含挂载的 Junction）
    <lease_id>.toml                    # 租约元数据与已挂载 Junction 清单（位于 Worktree 之外）
  skills/                              # 单份独立专业 Skill（纯 Markdown，按会话按需挂载）
```

---

## 7. 既有资产参考清单与防牢笼自检

### 按需参考清单（仅作零件参考，不直接继承架构）

| 来源项目 | 仅建议参考的单个零件 | 明确舍弃的包袱 |
| :--- | :--- | :--- |
| `d:\Code\Plugin\agy-hub` | `src/core/worktree.ts`（脏区快照 + Junction + 预检合流）、`wave-board.ts`、`codex-quota.ts`、`codex-accounts.ts`、`dsh-pools.ts`、`nesting.ts`、`backends/{codex,dsh}.ts`、`display_prompt` 隔离（其中 `dsh-pools.ts` / `backends/dsh.ts` 暂缓至 Claude/DSH 接入阶段参考） | 宿主 MCP 插件形态局限、前期复杂的配置面板历史过渡代码 |
| `D:\Code\Agent\Meridian`（已封存） | Rust 子进程树取消与 Windows 清理写法、后续若加壳时的极薄 Tauri v2 与 D65 暗房视觉 Token | 14-crate 重型预设骨架 |
| `D:\Code\Agent\video-workbench` | M4 阶段参考暗房播放器、逐帧导演批注回传、无头帧捕获与确定性 MP4 合成 | `gates.json`、`Stale Ripple`、`Detour`、MCP 画布血缘维护、强绑 Remotion 分层 Schema |
| `D:\Code\Agent\Meridian` (`archive/v0-ts-draft`) | `Traceleaf`「缩放定理」单会话纯粹性初心 | 早期无白板/无 Worktree 交接的无限递归树 |

### 演进纪律：每次加新抽象前的「反牢笼三问」

在写下任何新 Trait、新 MCP 工具或新状态字段前，必须先过这三关：

1. **它让模型比在原生终端里裸跑更强了吗？**（如果只是换个壳限制原生能力，直接砍掉。）
2. **这是在让模型替程序记账吗？**（血缘、位置、版本号、状态流转一律由程序自动记录，绝不塞给模型。）
3. **加完之后会在运行中途拦住模型吗？**（只提供事后检验与只读观测灯，不在运行中设门禁锁死探索。）
