//! 统一事件流与执行结果模型：将各家 CLI 的差异化输出归一化为同一组结构化事件。

use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::engine::switcher::EngineKind;

/// 单轮执行的最终结束状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    /// 正常完成。
    Completed,
    /// CLI 执行出错、返回异常退出码或模型报错。
    Failed,
    /// 被用户 Ctrl+C 或程序主动取消。
    Aborted,
    /// 超过设定超时时长被强制中止进程树。
    TimedOut,
}

impl TurnStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Aborted => "aborted",
            Self::TimedOut => "timed_out",
        }
    }
}

/// 引擎无关的归一化实时事件流（供终端打印、后续 HTTP SSE 与日志共用）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    /// 底层 CLI 已初始化并返回可用于续聊的原生会话 ID。
    SessionReady {
        engine: EngineKind,
        native_session_id: String,
    },
    /// 思考过程增量文本。
    ThinkingDelta { text: String },
    /// 助手正式回复增量文本。
    TextDelta { text: String },
    /// 工具开始执行。
    ToolStart {
        call_id: String,
        tool_name: String,
        args_summary: String,
    },
    /// 工具执行中的部分输出更新。
    ToolUpdate {
        call_id: String,
        tool_name: String,
        output_preview: String,
    },
    /// 工具执行结束。
    ToolEnd {
        call_id: String,
        tool_name: String,
        is_error: bool,
        duration_ms: Option<u64>,
        output_preview: String,
    },
    /// 底层引擎自动重试提示。
    Retry {
        attempt: u64,
        max_attempts: Option<u64>,
        message: String,
    },
    /// 非致命告警（如偶发无法解析的杂散日志行）。
    Warning { message: String },
    /// 错误信息。
    Error { message: String },
    /// 本轮执行收尾汇总事件。
    TurnCompleted {
        status: TurnStatus,
        final_text: String,
        native_session_id: Option<String>,
        error_message: Option<String>,
    },
}

/// 启动一轮执行所需的调用参数。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunOptions {
    /// 用户本轮输入提示词（通过标准输入管道或 `-p=` 原样传入，绝不混入系统模板）。
    pub prompt: String,
    /// 通过目标引擎官方系统指令通道投递的背景文本（用于显式覆盖或原生 JSONL 失败降级：
    /// Pi `--append-system-prompt`、Codex `-c developer_instructions`、Claude `--append-system-prompt`）。
    pub system_context: Option<String>,
    /// 当 `pi` 需挂载投影生成或增量追加后的 v3 JSONL 会话文件时，显式传入 `--session <文件路径>`。
    pub pi_session_file: Option<PathBuf>,
    /// 仅供 `agy` 官方 `PreInvocation` 钩子读取的一次性结构化检查点载荷路径。
    pub agy_hook_file: Option<PathBuf>,
    /// 当 `agy` 尚未安装 `agy-bridge` 钩子插件时，仅在接棒首轮透明降级前置的前情摘要（绝不伪造 `AGENTS.md`）。
    pub agy_prompt_prefix: Option<String>,
    /// 本轮按需挂载的便携 Skill 路径列表（对应 Pi `--skill` 等原生通道）。
    pub skill_paths: Vec<PathBuf>,
    /// 可选模型覆盖（优先级高于 Profile 默认配置）。
    pub model_override: Option<String>,
    /// 思考强度等级（如 `off`、`low`、`medium`、`high`、`xhigh`）。
    pub thinking_level: Option<String>,
    /// 单轮最大超时时间；超时后整棵进程树将被强制清理。
    pub timeout: Option<Duration>,
    /// 透传给原生 CLI 的额外参数。
    pub extra_args: Vec<String>,
}

/// 单轮执行的最终汇总返回结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnResult {
    pub engine: EngineKind,
    pub status: TurnStatus,
    pub native_session_id: Option<String>,
    pub final_text: String,
    pub thinking_text: String,
    pub error_message: Option<String>,
    pub exit_code: Option<i32>,
    pub stderr_tail: String,
}
