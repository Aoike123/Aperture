//! Pi CLI 适配器：以 `--mode json` 驱动干净的 API 协议引擎，
//! 通过标准输入管道无损传递提示词，逐行解析 JSONL 事件流并托管整棵进程树。

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value as JsonValue;

use crate::engine::event::{AgentEvent, RunOptions, TurnResult, TurnStatus};
use crate::engine::launch::LaunchContext;
use crate::engine::runner::{
    ParsedTurn, PreparedCommand, ProcessOutcome, StreamParser, derive_failure_message, json_bool,
    json_str, json_str_or, json_u64, resolve_cli_binary, run_streaming_command, truncate_chars,
};
use crate::engine::switcher::EngineKind;
use crate::infra::paths::write_text_file;
use crate::infra::process::{CancelHandle, headless_command};

const MAX_PREVIEW_CHARS: usize = 200;

/// 解析 `pi` 可执行文件路径：优先按 `PATH` 查找，Windows 下额外兜底 `~/.pi/agent/bin/pi.cmd`。
pub fn resolve_pi_binary(hint: &Path) -> PathBuf {
    let mut fallbacks = Vec::new();
    #[cfg(windows)]
    {
        let raw = hint.to_string_lossy();
        if raw.eq_ignore_ascii_case("pi") || raw.eq_ignore_ascii_case("pi.cmd") {
            if let Some(home) = env::var_os("USERPROFILE") {
                fallbacks.push(PathBuf::from(home).join(".pi/agent/bin/pi.cmd"));
            }
        }
    }
    resolve_cli_binary(hint, &fallbacks)
}

/// 返回当前成员在 `pi` 下的跨槽位系统背景文件路径（`sessions/<id>/native/pi/context-<member>.md`）。
pub fn pi_context_file(ctx: &LaunchContext) -> PathBuf {
    ctx.native_dir.join(format!("context-{}.md", ctx.member_name))
}

/// 根据 [`LaunchContext`] 与 [`RunOptions`] 组装 `pi --mode json` 启动命令。
pub fn build_pi_command(ctx: &LaunchContext, opts: &RunOptions) -> Command {
    let binary = resolve_pi_binary(&ctx.target.binary_hint);
    let mut cmd = headless_command(binary);
    cmd.args(["--mode", "json"]);

    if let Some(session_file) = &opts.pi_session_file {
        cmd.arg("--session").arg(session_file);
    } else if let Some(id) = &ctx.native_session_id {
        cmd.args(["--session-id", id]);
    }
    if let Some(model) = opts.model_override.as_ref().or(ctx.target.model.as_ref()) {
        cmd.args(["--model", model]);
    }
    if let Some(thinking) = &opts.thinking_level {
        cmd.args(["--thinking", thinking]);
    }
    // 跨槽位提炼背景通过 Pi 原生 `--append-system-prompt` 注入，绝不污染 `stdin` 用户原话。
    if opts
        .system_context
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
    {
        cmd.arg("--append-system-prompt").arg(pi_context_file(ctx));
    }
    for skill in &opts.skill_paths {
        cmd.arg("--skill").arg(skill);
    }
    if !opts.extra_args.is_empty() {
        cmd.args(&opts.extra_args);
    }

    cmd.current_dir(&ctx.work_dir);
    cmd.envs(&ctx.env);
    cmd.stdin(Stdio::piped());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd
}

/// 在 `ctx` 准备好的 Worktree 与隔离环境中运行一轮 `pi --mode json`。
pub fn run_pi_turn(
    ctx: &LaunchContext,
    opts: &RunOptions,
    on_event: &mut dyn FnMut(&AgentEvent),
) -> Result<TurnResult, String> {
    run_pi_turn_with_hook(ctx, opts, |_| {}, on_event)
}

/// 运行一轮 `pi --mode json`，并在子进程拉起后立即通过 `on_spawn` 暴露取消句柄。
pub fn run_pi_turn_with_hook<H>(
    ctx: &LaunchContext,
    opts: &RunOptions,
    on_spawn: H,
    on_event: &mut dyn FnMut(&AgentEvent),
) -> Result<TurnResult, String>
where
    H: FnOnce(CancelHandle),
{
    if ctx.target.engine != EngineKind::Pi {
        return Err(format!(
            "PiAdapter cannot run engine `{}`",
            ctx.target.engine.as_str()
        ));
    }

    if let Some(session_dir) = ctx.env.get("PI_CODING_AGENT_SESSION_DIR") {
        fs::create_dir_all(session_dir)
            .map_err(|e| format!("failed to create pi session dir {session_dir}: {e}"))?;
    }

    let ctx_file = pi_context_file(ctx);
    if let Some(sys_ctx) = opts
        .system_context
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        write_text_file(&ctx_file, sys_ctx)?;
    } else if ctx_file.is_file() {
        let _ = fs::remove_file(&ctx_file);
    }

    let prepared = PreparedCommand {
        command: build_pi_command(ctx, opts),
        stdin_payload: Some(opts.prompt.as_bytes().to_vec()),
    };
    run_streaming_command(
        prepared,
        opts.timeout,
        ctx.native_session_id.clone(),
        PiStreamState::default(),
        on_spawn,
        on_event,
    )
}

#[derive(Debug, Default)]
pub(crate) struct PiStreamState {
    pub native_session_id: Option<String>,
    pub thinking_text: String,
    pub streamed_text: String,
    pub authoritative_text: String,
    pub has_authoritative_text: bool,
    pub stop_reason: Option<String>,
    pub assistant_error: Option<String>,
    pub settled_aborted: bool,
}

impl StreamParser for PiStreamState {
    fn engine(&self) -> EngineKind {
        EngineKind::Pi
    }

    fn on_line(&mut self, line: &str, on_event: &mut dyn FnMut(&AgentEvent)) {
        apply_pi_event_line(self, line, on_event);
    }

    fn finish(
        mut self,
        outcome: ProcessOutcome,
        fallback_native_id: Option<String>,
    ) -> ParsedTurn {
        if self.assistant_error.is_none() && !outcome.cancelled {
            if let Some(err) = outcome.writer_error {
                self.assistant_error = Some(err);
            }
        }

        let status = resolve_turn_status(
            outcome.timed_out,
            outcome.cancelled,
            &self,
            outcome.exit_code,
        );
        let final_text = if self.has_authoritative_text {
            self.authoritative_text
        } else {
            self.streamed_text
        };
        let error_message = if status == TurnStatus::Failed && self.assistant_error.is_none() {
            Some(derive_failure_message(
                EngineKind::Pi,
                outcome.exit_code,
                &outcome.stderr_tail,
            ))
        } else {
            self.assistant_error
        };

        ParsedTurn {
            status,
            native_session_id: self.native_session_id.or(fallback_native_id),
            final_text,
            thinking_text: self.thinking_text,
            error_message,
        }
    }
}

fn resolve_turn_status(
    timed_out: bool,
    cancelled: bool,
    state: &PiStreamState,
    exit_code: Option<i32>,
) -> TurnStatus {
    if timed_out {
        return TurnStatus::TimedOut;
    }
    if cancelled || state.settled_aborted || state.stop_reason.as_deref() == Some("aborted") {
        return TurnStatus::Aborted;
    }
    // 注意：Pi 在 `--mode json` 下即使模型返回 error 也可能以退出码 0 退出，因此必须核查 stopReason。
    if state.stop_reason.as_deref() == Some("error")
        || state.assistant_error.is_some()
        || exit_code != Some(0)
    {
        return TurnStatus::Failed;
    }
    TurnStatus::Completed
}

/// 解析单行 `pi --mode json` 记录并更新累计状态，同时向外派发归一化事件。
pub(crate) fn apply_pi_event_line(
    state: &mut PiStreamState,
    line: &str,
    on_event: &mut dyn FnMut(&AgentEvent),
) {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return;
    }
    let val = match serde_json::from_str::<JsonValue>(trimmed) {
        Ok(v) => v,
        Err(err) => {
            on_event(&AgentEvent::Warning {
                message: format!("ignored non-JSON line ({err}): {}", truncate_chars(trimmed, 120)),
            });
            return;
        }
    };
    let Some(event_type) = json_str(&val, "type") else {
        return;
    };

    match event_type {
        "session" => {
            if let Some(id) = json_str(&val, "id") {
                state.native_session_id = Some(id.to_string());
                on_event(&AgentEvent::SessionReady {
                    engine: EngineKind::Pi,
                    native_session_id: id.to_string(),
                });
            }
        }
        "message_update" => handle_message_update(state, &val, on_event),
        "message_end" => handle_message_end(state, &val, on_event),
        "tool_execution_start" => on_event(&AgentEvent::ToolStart {
            call_id: json_str_or(&val, "toolCallId", ""),
            tool_name: json_str_or(&val, "toolName", "unknown"),
            args_summary: val
                .get("args")
                .map(|a| truncate_chars(&a.to_string(), MAX_PREVIEW_CHARS))
                .unwrap_or_default(),
        }),
        "tool_execution_update" => on_event(&AgentEvent::ToolUpdate {
            call_id: json_str_or(&val, "toolCallId", ""),
            tool_name: json_str_or(&val, "toolName", "unknown"),
            output_preview: val
                .get("partialResult")
                .map(extract_tool_result_preview)
                .unwrap_or_default(),
        }),
        "tool_execution_end" => on_event(&AgentEvent::ToolEnd {
            call_id: json_str_or(&val, "toolCallId", ""),
            tool_name: json_str_or(&val, "toolName", "unknown"),
            is_error: json_bool(&val, "isError").unwrap_or(false),
            duration_ms: json_u64(&val, "durationMs"),
            output_preview: val
                .get("result")
                .map(extract_tool_result_preview)
                .unwrap_or_default(),
        }),
        "auto_retry_start" => on_event(&AgentEvent::Retry {
            attempt: json_u64(&val, "attempt").unwrap_or(1),
            max_attempts: json_u64(&val, "maxAttempts"),
            message: json_str_or(&val, "errorMessage", "retrying"),
        }),
        "auto_retry_end" if json_bool(&val, "success") == Some(false) => {
            let message = json_str_or(&val, "finalError", "auto retry exhausted");
            state.assistant_error = Some(message.clone());
            on_event(&AgentEvent::Error { message });
        }
        "agent_settled" if json_bool(&val, "aborted") == Some(true) => {
            state.settled_aborted = true;
        }
        _ => {}
    }
}

fn handle_message_update(
    state: &mut PiStreamState,
    val: &JsonValue,
    on_event: &mut dyn FnMut(&AgentEvent),
) {
    let Some(inner) = val.get("assistantMessageEvent") else {
        return;
    };
    match json_str(inner, "type") {
        Some("thinking_delta") => {
            if let Some(delta) = json_str(inner, "delta") {
                state.thinking_text.push_str(delta);
                on_event(&AgentEvent::ThinkingDelta {
                    text: delta.to_string(),
                });
            }
        }
        Some("text_delta") => {
            if let Some(delta) = json_str(inner, "delta") {
                state.streamed_text.push_str(delta);
                on_event(&AgentEvent::TextDelta {
                    text: delta.to_string(),
                });
            }
        }
        Some("error") => {
            let message = json_str(inner, "error")
                .or_else(|| inner.get("error").and_then(|e| json_str(e, "errorMessage")))
                .or_else(|| json_str(inner, "reason"))
                .unwrap_or("provider stream error")
                .to_string();
            state.assistant_error = Some(message.clone());
            on_event(&AgentEvent::Error { message });
        }
        _ => {}
    }
}

fn handle_message_end(
    state: &mut PiStreamState,
    val: &JsonValue,
    on_event: &mut dyn FnMut(&AgentEvent),
) {
    let Some(msg) = val.get("message") else {
        return;
    };
    if json_str(msg, "role") != Some("assistant") {
        return;
    }
    if let Some(text) = extract_assistant_text(msg) {
        state.authoritative_text = text;
        state.has_authoritative_text = true;
    }
    if let Some(reason) = json_str(msg, "stopReason") {
        state.stop_reason = Some(reason.to_string());
    }
    if let Some(err) = json_str(msg, "errorMessage") {
        if !err.is_empty() {
            state.assistant_error = Some(err.to_string());
            on_event(&AgentEvent::Error {
                message: err.to_string(),
            });
        }
    } else if state.stop_reason.as_deref() == Some("error") && state.assistant_error.is_none() {
        let message = "assistant finished with stopReason=error".to_string();
        state.assistant_error = Some(message.clone());
        on_event(&AgentEvent::Error { message });
    }
}

fn extract_assistant_text(msg: &JsonValue) -> Option<String> {
    let content = msg.get("content")?;
    if let Some(s) = content.as_str() {
        return Some(s.to_string());
    }
    let blocks = content.as_array()?;
    let mut combined = String::new();
    let mut found = false;
    for block in blocks {
        if json_str(block, "type") == Some("text") {
            if let Some(text) = json_str(block, "text") {
                combined.push_str(text);
                found = true;
            }
        }
    }
    if found { Some(combined) } else { None }
}

fn extract_tool_result_preview(result: &JsonValue) -> String {
    if let Some(blocks) = result.get("content").and_then(JsonValue::as_array) {
        let texts: Vec<&str> = blocks.iter().filter_map(|b| json_str(b, "text")).collect();
        if !texts.is_empty() {
            return truncate_chars(&texts.join("\n"), MAX_PREVIEW_CHARS);
        }
    }
    truncate_chars(&result.to_string(), MAX_PREVIEW_CHARS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_full_pi_jsonl_lifecycle() {
        let lines = [
            r#"{"type":"session","version":3,"id":"sess-abc-123","timestamp":"2026-12-10T00:00:00Z","cwd":"D:/repo"}"#,
            r#"{"type":"message_update","assistantMessageEvent":{"type":"thinking_delta","contentIndex":0,"delta":"思考中"}}"#,
            r#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":1,"delta":"你好"}}"#,
            r#"{"type":"tool_execution_start","toolCallId":"c1","toolName":"read","args":{"path":"README.md"}}"#,
            r#"{"type":"tool_execution_end","toolCallId":"c1","toolName":"read","result":{"content":[{"type":"text","text":"ok"}]},"isError":false,"durationMs":12}"#,
            r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"你好，已完成。"}],"stopReason":"stop"}}"#,
            r#"{"type":"agent_settled","aborted":false}"#,
        ];

        let mut state = PiStreamState::default();
        let mut events = Vec::new();
        for line in lines {
            apply_pi_event_line(&mut state, line, &mut |ev| events.push(ev.clone()));
        }

        assert_eq!(state.native_session_id.as_deref(), Some("sess-abc-123"));
        assert_eq!(state.thinking_text, "思考中");
        assert_eq!(state.authoritative_text, "你好，已完成。");
        assert_eq!(state.stop_reason.as_deref(), Some("stop"));
        assert!(!state.settled_aborted);
        assert!(matches!(events[0], AgentEvent::SessionReady { .. }));
        assert!(events.iter().any(|e| matches!(e, AgentEvent::ToolStart { .. })));
        assert!(events.iter().any(|e| matches!(e, AgentEvent::ToolEnd { duration_ms: Some(12), .. })));
    }

    #[test]
    fn detects_assistant_error_and_aborted_states() {
        let mut err_state = PiStreamState::default();
        apply_pi_event_line(
            &mut err_state,
            r#"{"type":"message_end","message":{"role":"assistant","content":[],"stopReason":"error","errorMessage":"API 429"}}"#,
            &mut |_| {},
        );
        assert_eq!(resolve_turn_status(false, false, &err_state, Some(0)), TurnStatus::Failed);

        let mut abort_state = PiStreamState::default();
        apply_pi_event_line(&mut abort_state, r#"{"type":"agent_settled","aborted":true}"#, &mut |_| {});
        assert_eq!(resolve_turn_status(false, false, &abort_state, Some(0)), TurnStatus::Aborted);
    }

    #[test]
    fn builds_pi_command_with_native_system_prompt_and_skills() {
        use crate::engine::switcher::EngineTarget;
        use crate::session::WorkspaceMode;
        use std::collections::BTreeMap;

        let ctx = LaunchContext {
            session_id: "s1".into(), member_name: "main".into(), project_id: "p1".into(),
            workspace_mode: WorkspaceMode::Inherit, work_dir: PathBuf::from("/repo"),
            extra_dirs: Vec::new(), lease_id: None,
            board_path: PathBuf::from("/home/s1/board.jsonl"),
            native_dir: PathBuf::from("/home/s1/native/pi"),
            target: EngineTarget {
                profile_name: "default".into(), engine: EngineKind::Pi,
                binary_hint: PathBuf::from("/mock/pi"), model: None,
                isolated_env: BTreeMap::new(),
            },
            native_session_id: None, env: BTreeMap::new(),
        };
        let cmd = build_pi_command(&ctx, &RunOptions {
            prompt: "只答复OK".into(),
            system_context: Some("前序上下文".into()),
            skill_paths: vec![PathBuf::from("/skills/rust")],
            ..Default::default()
        });
        let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(args.windows(2).any(|w| w[0] == "--append-system-prompt" && w[1].contains("context-main.md")));
        assert!(args.windows(2).any(|w| w == ["--skill", "/skills/rust"]));

        let mut ctx_with_id = ctx.clone();
        ctx_with_id.native_session_id = Some("old-id".into());
        let session_cmd = build_pi_command(&ctx_with_id, &RunOptions {
            prompt: "原生续聊".into(),
            pi_session_file: Some(PathBuf::from("/home/s1/native/pi/projected.jsonl")),
            ..Default::default()
        });
        let s_args: Vec<String> = session_cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(s_args.windows(2).any(|w| w == ["--session", "/home/s1/native/pi/projected.jsonl"]));
        assert!(!s_args.iter().any(|a| a == "--session-id"));
    }
}
