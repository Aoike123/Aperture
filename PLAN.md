# Aperture 架构纲领与演进计划

## 1. 纯粹定位

**Aperture** 是一个独立于宿主 IDE 的薄核多引擎 Agent 工作台与原生桌面应用：

- **双薄 Crate 封顶，内核与壳彻底解耦**：
  1. **`aperture`（核心库 `aperture-core` + `aperture` CLI）**：仅依赖 Rust 标准库与 `serde`、`serde_json`、`toml`，承载全部确定性物理能力与零依赖本地 Loopback HTTP/1.1 + SSE 控制面；
  2. **`aperture-desktop`（`desktop/` 独立第二 crate）**：极薄 Tauri v2 原生 Windows 桌面壳，动态拉起本机回环控制面并挂载 `ui/` 离线 D65 暗房界面，窗口关闭时同步销毁服务与整棵子进程树。
- **四引擎平权与原生自由**：原生接入 **`pi`**（干净的多 Provider API 协议接入引擎）、**`codex`**（Codex CLI）、**`agy`**（Antigravity CLI）、**`claude`**（Claude Code CLI）四家引擎与多账号槽位，保证任一引擎单独运行或跨槽位轮换时均完整保留原生工具链、流式输出、可靠取消与多轮续聊体验。

---

## 2. 第一公理、四条铁律与反牢笼三问

### 第一公理：缩放定理（Scaling Law for Agent Harnesses）

> **缩小单会话业务面，放大单会话自由度——无论是管理者 AI 还是工人 AI 都要遵守。**

- **业务面窄**：每个会话成员聚焦单一清晰职责与独立工作场地，避免派单状态、全局账本与跨模块杂音污染同一上下文。
- **自由度大**：划清边界后完全信任模型的原生执行力（原生文件读写、执行命令、运行测试、自由选择创作与工程工具链），绝不用冗长教条或运行中关卡束缚探索。

### 四条工程红线（4 Iron Red Lines）

1. **绝不让模型替系统记账**
   - 禁止通过 MCP 或结构化表单要求模型维护画布节点、血缘拓扑、修订卡片或状态机字段。所有导出物发现、红笔帧快照、对话账本、轨迹时间戳与版本关系一律由程序从文件系统与调度上下文自动记录。
2. **零运行中流程锁与门禁**
   - 运行中途绝不设审批门、进度阻塞锁或强制回退状态机。路径边界校验（`allowed_paths`）与合流冲突检查均为回合结束后的确定性物理操作；配额与健康度仅作选路前置输入与 UI 只读观测灯；当失败前已发生磁盘脏写时，程序主动阻断自动降级重放。
3. **100% 保留原生 CLI 自由**
   - 不劫持或替换原生文件读写与 Shell 工具，不设工具分步解锁机制。四家引擎（`pi`、`codex`、`agy`、`claude`）的原生参数、环境隔离与工具能力完整透传，增量专长仅通过单份纯文本 Skill 或外部独立命令行按需挂载。
4. **薄 Rust 底座 + 零业务仓侵入**
   - 严格守住 **1–2 个 Rust crate 封顶**（核心 crate `aperture` + 独立极薄桌面壳 `aperture-desktop`）；`ui/` 离线前端资产与纯文本 Skill 均零打包器、零外部 CDN 依赖。
   - 所有全局配置、账号隔离目录、算力经济账本、会话账本、运行轨迹、共享白板、导演红笔批注快照与 Worktree 租约统一存放在电脑级 `~/.aperture/`，绝不在目标业务仓库内生成任何隐藏状态文件。

### 演进纪律：每次加新抽象前的「反牢笼三问」

在引入任何新 Trait、新接口或新状态字段前，必须先通过三道自检：

1. **它让模型比在原生终端里裸跑更强了吗？**（如果只是换个壳限制原生能力，直接砍掉。）
2. **这是在让模型替程序记账吗？**（归属、位置、序号、状态流转一律由程序自动记录，绝不塞给模型。）
3. **加完之后会在运行中途拦住模型吗？**（只提供事后确定性检验与只读观测灯，不在运行中设门禁锁死探索。）

---

## 3. 极简三层架构

| 层级 | 职责边界 | 技术形态 |
| :--- | :--- | :--- |
| **Layer 1：Rust 薄物理核（`aperture-core`）** | 原生 CLI 子进程拉起与 Windows Job Object / Unix 进程组可靠取消、四引擎事件流归一化、跨槽位原生会话投影、多账号环境隔离、Git Worktree + Windows Junction 租约与预检合流、`#seq` 持久化共享白板、确定性算力经济账本、全链路轨迹看板与 M4 零记账导出物扫描/红笔批注存储 | 核心单 crate（`std` + `serde` / `serde_json` / `toml`） |
| **Layer 2：离线暗房工作台与桌面壳（`ui/` + `desktop/`）** | 零依赖本地 Loopback HTTP/1.1 + SSE 控制面（含 CSRF Origin 护栏、配置热重载与 HTTP `206` 字节范围媒体流）、`ui/` 模块化离线 D65 暗房前端（直达 `@member`、可视化号池/Skill 抽屉、逐帧视频红笔框选与代码行批注）、以及 `desktop/` Tauri v2 原生 Windows 桌面壳 | `aperture serve` + `ui/{index.html,styles.css,app.js,stage.js}` + `aperture-desktop.exe` |
| **Layer 3：无牢笼扩展面（Rust 编译圈之外）** | 会话级按需挂载的单份纯文本专业 Skill；各隔离创作空间自由技术栈产出的多媒体/网页/文档导出物汇聚预览与人类导演批注闭环 | `~/.aperture/skills/*.md` + 任意原生创作/工程工具链 |

---

## 4. 四引擎原生接入与投影矩阵

| 引擎 | 核心定位 | 非交互流式协议 | 会话续聊与目录隔离 | 跨槽位原生上下文投影通道 | 原生工具链保留 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **`pi`** | 多 Provider 干净 API 协议引擎（承载 OpenAI / Anthropic / Gemini / DeepSeek / OpenRouter 等 API 模型） | `pi -p --mode json`（stdin 投递 Prompt，JSONL 事件流） | `--session <file>`、`PI_CODING_AGENT_SESSION_DIR`、`PI_CODING_AGENT_DIR` | 原生合成/增量追加 Pi v3 对话树 JSONL（失败降级 `--append-system-prompt`） | 完整保留内置文件读写、Shell 执行与 `--skill` |
| **`codex`** | OpenAI Codex 原生 CLI | `codex exec --json -`（或 `codex exec resume <id> --json -`） | `CODEX_HOME`、`--cd`、`--add-dir` | 原生合成独立 `rollout-*.jsonl` 会话（零 SQLite 侵入，失败降级 `-c developer_instructions`） | 完整保留原生沙箱、命令执行与文件工具链 |
| **`agy`** | Antigravity 原生 CLI | `agy -p=<prompt> --output-format stream-json` | `-r <conversation_id>`、`--add-dir` | 官方 `PreInvocation` 钩子 `systemMessage` 检查点注入（未装桥接插件时透明降级首轮摘要前缀） | 完整保留原生工具链、MCP 与插件体系 |
| **`claude`** | Claude Code 原生 CLI（别名 `cc`） | `claude -p --verbose --output-format stream-json`（stdin 投递 Prompt） | `--resume <id>`、`CLAUDE_CONFIG_DIR`、`--add-dir` | 原生合成项目级 `projects/<encoded-cwd>/<uuid>.jsonl`（失败降级 `--append-system-prompt`） | 完整保留原生文件读写、Bash、搜索与子工具链 |

### Windows 物理底座准则

1. **进程树完整回收**：通过 Windows Job Object（`KILL_ON_JOB_CLOSE`）托管整棵子进程树，覆盖 `.cmd` 包装脚本拉起的深层运行时子进程；单轮取消、超时或 `aperture-desktop.exe` 窗口关闭时均确保零孤儿进程残留。
2. **无损参数与 Prompt 投递**：规避长文本跨 `.cmd` 转义失真，统一优先经 stdin 或确定性文件/钩子通道投递载荷。
3. **二进制与多号池热可配**：`~/.aperture/config.toml` 同时支持 CLI 编辑与 UI 抽屉在线热重载（`PUT /api/config`），覆盖 PATH 自动探测、自定义可执行文件路径以及 `<engine>:<profile>` 独立凭据/HOME 隔离。

---

## 5. 电脑级运行态目录规划（`~/.aperture/`）

业务仓库始终保持零污染，Aperture 全部运行态收敛于 `~/.aperture/`（可通过 `APERTURE_HOME` 或 `aperture-desktop --home` 覆写）：

```text
~/.aperture/
  config.toml                          # 全局引擎槽位配置、默认轮换顺序与轨迹开关（支持热重载）
  workspaces/<project_id>.toml         # 项目级 SharedWorkspace 公共继承规则与附加目录
  accounts/<engine>/<profile>/         # 多账号槽位隔离 HOME 与凭据目录（按需创建）
  economy/
    state.toml                         # 各槽位配额冷却、鉴权阻断与累计吞吐状态（懒创建）
    usage.jsonl                        # 按轮次追加的算力消耗流水账本（懒创建）
  sessions/<session_id>/
    session.toml                       # 顶层会话元数据、成员槽位绑定与同步游标
    transcript.jsonl                   # 跨槽位中立对话增量账本（人类纯净轮次）
    trace.jsonl                        # 可一键零开销关闭的全链路运行轨迹看板
    board.jsonl                        # 会话级 #seq 共享通信白板（懒创建）
    annotations/                       # M4 导演红笔批注日志（annotations.jsonl）与标注帧快照（frame-<seq>.png）
    native/<engine>/                   # 会话归属的原生投影与钩子载荷文件
  worktrees/<project_id>/
    <lease_id>/                        # 独占分离 HEAD Git Worktree（含挂载的 Windows Junction）
    <lease_id>.toml                    # Worktree 租约元数据与挂载清单（位于工作树外部）
  skills/
    <skill_name>.md                    # 单份便携纯文本专业 Skill（按需挂载，支持 UI 增删改查）
```

---

## 6. 演进里程碑全貌（M0 → M4）

### M0 — 物理地基与单引擎原生托管（已交付）
- **核心交付**：单一薄 Rust crate、`SharedWorkspace` + `WorktreeLease`（Windows Junction 零拷贝共享大型依赖、`.env` 独立复制、安全先卸载后回收）、`Session` / `Member` / `LaunchContext` 启动契约，以及基于 Windows Job Object 的子进程树流式托管与无孤儿取消。

### M1 — 四引擎槽位轮换、原生投影与本地控制面（已交付）
- **核心交付**：`pi`、`codex`、`agy`、`claude` 四引擎流式适配器与多账号槽位轮换（`EngineSlot`）、跨槽位原生 JSONL / 官方钩子会话投影、自动脱敏且可零开销关闭的全链路轨迹看板（`trace.jsonl`），以及零依赖本地 Loopback HTTP/1.1 + SSE 控制面。

### M2 — 确定性算力经济账本与 Worktree 预检合流（已交付）
- **核心交付**：`EconomyLedger`（自动识别 429 配额限流、401/403 鉴权阻断与瞬态超时，执行指数退避冷却、到期自动恢复、手动一键解封与健康槽位优先路由）、工作区脏写指纹守卫（失败前已产生磁盘修改时阻断盲目降级重放），以及 Worktree 事后变更采集、`allowed_paths` 越界核验、`git apply --check --binary` 无损冲突预检与安全合流回主仓。

### M3 — 极简 `#seq` 共享白板与熔断唤醒协作（已交付）
- **核心交付**：按 `#seq` 懒创建追加的会话级 `board.jsonl`、免疫邮箱与行内代码误判的 `@mention` / `@all` 解析器、协议摘要与纯净对话分离的 `dispatch_board_wakeups` 异步唤醒器（内置每轮硬熔断上限与平铺单层成员防递归嵌套），以及 `~/.aperture/skills/*.md` 便携单份专业 Skill 解析与可视化管理。

### M4 — 零记账导出物舞台、导演红笔与原生桌面成品（已交付）
- **核心交付**：`aperture_core::stage` 自动跨成员工作区扫描多媒体/HTML/文档导出物（严密跳过 `.git`、依赖目录与挂载 Junction，防符号链接越界）、HTTP `206` 字节范围流式寻帧、逐帧/区域/代码行导演红笔批注（纯标准库 Base64 PNG 快照落盘至 `~/.aperture/sessions/<id>/annotations/` 并生成原生续聊指令直达 `@member`）、`ui/` 模块化离线 D65 暗房工作台，以及 `desktop/`（`aperture-desktop.exe`）Tauri v2 原生 Windows 桌面应用。
