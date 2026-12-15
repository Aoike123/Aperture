//! Antigravity CLI (`agy`) 适配器：以 `agy --output-format stream-json -p=<prompt>`
//! 驱动原生 Antigravity 引擎，完整保留 `--add-dir`、`-r/--conversation` 续聊与原生工具链。

use std::collections::HashSet;
use std::env;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value as JsonValue;

use crate::engine::event::{AgentEvent, RunOptions, TurnResult, TurnStatus};
use crate::engine::launch::LaunchContext;
use crate::projection::agy_bridge::AGY_HOOK_FILE_ENV;
use crate::engine::runner::{
    ParsedTurn, PreparedCommand, ProcessOutcome, StreamParser, derive_failure_message, json_str,
    json_u64, resolve_cli_binary, run_streaming_command, truncate_chars,
};
use crate::engine::switcher::EngineKind;
use crate::infra::process::{CancelHandle, headless_command};

const MAX_PREVIEW_CHARS: usize = 200;

/// 解析 `agy` 可执行文件路径：优先查找 `PATH`，Windows 下兜底 `%LOCALAPPDATA%\agy\bin\agy.exe`。
pub fn resolve_agy_binary(hint: &Path) -> PathBuf {
    let mut fallbacks = Vec::new();
    #[cfg(windows)]
    {
        let raw = hint.to_string_lossy();
        if raw.eq_ignore_ascii_case("agy") || raw.eq_ignore_ascii_case("agy.exe") {
            if let Some(local) = env::var_os("LOCALAPPDATA") {
                fallbacks.push(PathBuf::from(local).join(r"agy\bin\agy.exe"));
            }
        }
    }
    resolve_cli_binary(hint, &fallbacks)
}

/// 根据 [`LaunchContext`] 与 [`RunOptions`] 组装 `agy` 无头流式命令。
pub fn build_agy_command(ctx: &LaunchContext, opts: &RunOptions) -> Command {
    let binary = resolve_agy_binary(&ctx.target.binary_hint);
    let mut cmd = headless_command(binary);
    cmd.args(["--output-format", "stream-json"]);

    if let Some(id) = &ctx.native_session_id {
        cmd.args(["--conversation", id]);
    }
    for extra in &ctx.extra_dirs {
        cmd.arg("--add-dir").arg(extra);
    }
    if let Some(model) = opts.model_override.as_ref().or(ctx.target.model.as_ref()) {
        cmd.args(["--model", model]);
    }
    // 重要：部分默认模型不支持 `--effort`，仅在调用方显式请求思考强度时透传。
    if let Some(effort) = &opts.thinking_level {
        let trimmed = effort.trim();
        if !trimmed.is_empty() {
            cmd.args(["--effort", trimmed]);
        }
    }
    if !opts.extra_args.is_empty() {
        cmd.args(&opts.extra_args);
    }

    // 仅当尚未安装 `agy-bridge` 钩子插件时才安全降级为接棒首轮前情前置（绝不伪造 AGENTS.md）；
    // 正常已桥接路径通过 `APERTURE_AGY_HOOK_FILE` 走官方 `PreInvocation` 钩子，保持 `-p=` 100% 纯净。
    let final_prompt = match opts
        .agy_prompt_prefix
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(prefix) => format!("{prefix}\n\n{}", opts.prompt),
        None => opts.prompt.clone(),
    };
    // 重要：`agy` 的 `-p` 为字符串标志；写成 `-p <arg>` 会误吞紧随其后的选项，
    // 必须粘合为 `-p=<prompt>` 单个参数，同时也能防止以 `-` 开头的提示词被解析成标志。
    cmd.arg(format!("-p={final_prompt}"));

    cmd.current_dir(&ctx.work_dir);
    cmd.envs(&ctx.env);
    if let Some(hook_file) = &opts.agy_hook_file {
        cmd.env(AGY_HOOK_FILE_ENV, hook_file);
    }
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd
}

/// 在 `ctx` 准备好的工作目录与环境中运行一轮 `agy --output-format stream-json`。
pub fn run_agy_turn(
    ctx: &LaunchContext,
    opts: &RunOptions,
    on_event: &mut dyn FnMut(&AgentEvent),
) -> Result<TurnResult, String> {
    run_agy_turn_with_hook(ctx, opts, |_| {}, on_event)
}

/// 运行一轮 `agy --output-format stream-json`，并在拉起后立即通过 `on_spawn` 暴露取消句柄。
pub fn run_agy_turn_with_hook<H>(
    ctx: &LaunchContext,
    opts: &RunOptions,
    on_spawn: H,
    on_event: &mut dyn FnMut(&AgentEvent),
) -> Result<TurnResult, String>
where
    H: FnOnce(CancelHandle),
{
    if ctx.target.engine != EngineKind::Agy {
        return Err(format!(
            "AgyAdapter cannot run engine `{}`",
            ctx.target.engine.as_str()
        ));
    }

    let prepared = PreparedCommand {
        command: build_agy_command(ctx, opts),
        stdin_payload: None,
    };
    run_streaming_command(
        prepared,
        opts.timeout,
        ctx.native_session_id.clone(),
        AgyStreamParser::default(),
        on_spawn,
        on_event,
    )
}

#[derive(Debug, Default)]
pub(crate) struct AgyStreamParser {
    pub native_session_id: Option<String>,
    pub thinking_text: String,
    pub streamed_text: String,
    pub authoritative_text: String,
    pub has_authoritative_text: bool,
    pub error_message: Option<String>,
    pub result_status: Option<TurnStatus>,
    started_steps: HashSet<String>,
}

impl AgyStreamParser {
    fn record_session_id(&mut self, id: &str, on_event: &mut dyn FnMut(&AgentEvent)) {
        let trimmed = id.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.native_session_id.is_none() {
            self.native_session_id = Some(trimmed.to_string());
            on_event(&AgentEvent::SessionReady {
                engine: EngineKind::Agy,
                native_session_id: trimmed.to_string(),
            });
        }
    }
}

impl StreamParser for AgyStreamParser {
    fn engine(&self) -> EngineKind {
        EngineKind::Agy
    }

    fn on_line(&mut self, line: &str, on_event: &mut dyn FnMut(&AgentEvent)) {
        apply_agy_event_line(self, line, on_event);
    }

    fn finish(self, outcome: ProcessOutcome, fallback_native_id: Option<String>) -> ParsedTurn {
        let status = if outcome.timed_out {
            TurnStatus::TimedOut
        } else if outcome.cancelled || self.result_status == Some(TurnStatus::Aborted) {
            TurnStatus::Aborted
        } else if self.result_status == Some(TurnStatus::Failed)
            || self.error_message.is_some()
            || outcome.exit_code != Some(0)
        {
            TurnStatus::Failed
        } else {
            TurnStatus::Completed
        };

        let final_text = if self.has_authoritative_text {
            self.authoritative_text
        } else {
            self.streamed_text
        };
        let error_message = if status == TurnStatus::Failed && self.error_message.is_none() {
            Some(derive_failure_message(
                EngineKind::Agy,
                outcome.exit_code,
                &outcome.stderr_tail,
            ))
        } else {
            self.error_message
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

/// 解析单行 `agy --output-format stream-json` NDJSON 事件并派发归一化事件。
pub(crate) fn apply_agy_event_line(
    state: &mut AgyStreamParser,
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
                message: format!(
                    "ignored non-JSON line ({err}): {}",
                    truncate_chars(trimmed, 120)
                ),
            });
            return;
        }
    };

    let Some(event_name) = json_str(&val, "event").or_else(|| json_str(&val, "type")) else {
        return;
    };

    match event_name {
        "init" => {
            if let Some(id) = json_str(&val, "conversation_id").or_else(|| {
                val.get("init")
                    .and_then(|obj| json_str(obj, "conversation_id"))
            }) {
                state.record_session_id(id, on_event);
            }
        }
        "step_update" => {
            let step = val.get("step_update").unwrap_or(&val);
            if let Some(id) = json_str(step, "conversation_id") {
                state.record_session_id(id, on_event);
            }
            handle_step_update(state, step, on_event);
        }
        "result" => {
            let res = val.get("result").unwrap_or(&val);
            if let Some(id) = json_str(res, "conversation_id") {
                state.record_session_id(id, on_event);
            }
            if let Some(response) = json_str(res, "response") {
                if !response.is_empty() {
                    state.authoritative_text = response.to_string();
                    state.has_authoritative_text = true;
                }
            }
            let status_upper = json_str(res, "status").unwrap_or("").to_ascii_uppercase();
            match status_upper.as_str() {
                "SUCCESS" | "OK" | "COMPLETED" => {
                    state.result_status = Some(TurnStatus::Completed);
                }
                "CANCELED" | "CANCELLED" | "ABORTED" => {
                    state.result_status = Some(TurnStatus::Aborted);
                }
                "ERROR" | "FAILED" => {
                    state.result_status = Some(TurnStatus::Failed);
                    let msg = json_str(res, "error")
                        .or_else(|| json_str(res, "message"))
                        .unwrap_or("agy execution failed")
                        .trim()
                        .to_string();
                    if !msg.is_empty() {
                        state.error_message = Some(msg.clone());
                        on_event(&AgentEvent::Error { message: msg });
                    }
                }
                _ => {}
            }
        }
        "error" => {
            let msg = json_str(&val, "error")
                .or_else(|| json_str(&val, "message"))
                .unwrap_or("agy stream error")
                .trim()
                .to_string();
            if !msg.is_empty() {
                state.error_message = Some(msg.clone());
                on_event(&AgentEvent::Error { message: msg });
            }
        }
        _ => {}
    }
}

fn handle_step_update(
    state: &mut AgyStreamParser,
    step: &JsonValue,
    on_event: &mut dyn FnMut(&AgentEvent),
) {
    let step_type = json_str(step, "step_type").unwrap_or("");
    // `user_input` 与 `system_message`（含 PreInvocation 钩子注入步骤）均为消息轨迹节点，绝非工具调用。
    if matches!(step_type, "user_input" | "system_message") {
        return;
    }

    if step_type == "agent_response" {
        if let Some(thinking) = json_str(step, "thinking_delta")
            .or_else(|| json_str(step, "thought_delta"))
            .filter(|s| !s.is_empty())
        {
            state.thinking_text.push_str(thinking);
            on_event(&AgentEvent::ThinkingDelta {
                text: thinking.to_string(),
            });
        }
        if let Some(delta) = json_str(step, "text_delta").filter(|s| !s.is_empty()) {
            state.streamed_text.push_str(delta);
            on_event(&AgentEvent::TextDelta {
                text: delta.to_string(),
            });
        }
        return;
    }

    if matches!(step_type, "thinking" | "thought" | "reasoning") {
        if let Some(thinking) = json_str(step, "thinking_delta")
            .or_else(|| json_str(step, "thought_delta"))
            .or_else(|| json_str(step, "text_delta"))
            .or_else(|| json_str(step, "text"))
            .filter(|s| !s.is_empty())
        {
            state.thinking_text.push_str(thinking);
            on_event(&AgentEvent::ThinkingDelta {
                text: thinking.to_string(),
            });
        }
        return;
    }

    // 其余 step_type 统一映射为工具调用起止事件。
    let step_idx_id = json_u64(step, "step_index")
        .map(|n| format!("step-{n}"))
        .unwrap_or_else(|| "step".to_string());
    let call_id = json_str(step, "call_id")
        .or_else(|| json_str(step, "id"))
        .map(str::to_string)
        .unwrap_or(step_idx_id);
    let tool_name = json_str(step, "tool_name")
        .or_else(|| json_str(step, "tool"))
        .filter(|s| !s.is_empty())
        .unwrap_or(if step_type.is_empty() {
            "tool"
        } else {
            step_type
        })
        .to_string();
    let state_upper = json_str(step, "state").unwrap_or("").to_ascii_uppercase();

    match state_upper.as_str() {
        "ACTIVE" | "RUNNING" | "PENDING" => {
            if state.started_steps.insert(call_id.clone()) {
                let args_summary = extract_step_preview(step);
                on_event(&AgentEvent::ToolStart {
                    call_id,
                    tool_name,
                    args_summary,
                });
            }
        }
        "DONE" | "COMPLETED" | "ERROR" | "FAILED" | "CANCELED" | "CANCELLED" => {
            let err_msg = json_str(step, "error")
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let is_error = matches!(
                state_upper.as_str(),
                "ERROR" | "FAILED" | "CANCELED" | "CANCELLED"
            ) || err_msg.is_some();
            let duration_ms = step
                .get("duration_seconds")
                .and_then(JsonValue::as_f64)
                .filter(|s| *s >= 0.0)
                .map(|s| (s * 1000.0).round() as u64);
            let output_preview = err_msg
                .map(|m| truncate_chars(m, MAX_PREVIEW_CHARS))
                .unwrap_or_else(|| extract_step_preview(step));
            on_event(&AgentEvent::ToolEnd {
                call_id,
                tool_name,
                is_error,
                duration_ms,
                output_preview,
            });
        }
        _ => {}
    }
}

fn extract_step_preview(step: &JsonValue) -> String {
    if let Some(text) = json_str(step, "command")
        .or_else(|| json_str(step, "path"))
        .or_else(|| json_str(step, "output"))
        .or_else(|| json_str(step, "summary"))
    {
        return truncate_chars(text, MAX_PREVIEW_CHARS);
    }
    if let Some(params) = step.get("parameters").or_else(|| step.get("args")) {
        return truncate_chars(&params.to_string(), MAX_PREVIEW_CHARS);
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::switcher::{EngineProfile, EngineTarget};
    use crate::session::WorkspaceMode;
    use std::collections::BTreeMap;

    #[test]
    fn parses_real_agy_stream_json_and_error_result() {
        let ok_lines = [
            r#"{"event":"init","conversation_id":"conv-3f8a","init":{"cwd":"D:\\repo","tools":[]}}"#,
            r#"{"event":"step_update","step_update":{"conversation_id":"conv-3f8a","step_index":0,"state":"DONE","step_type":"user_input"}}"#,
            r#"{"event":"step_update","step_update":{"conversation_id":"conv-3f8a","step_index":1,"state":"DONE","step_type":"system_message","duration_seconds":0}}"#,
            r#"{"event":"step_update","step_update":{"conversation_id":"conv-3f8a","step_index":2,"state":"ACTIVE","step_type":"run_command","command":"cargo check"}}"#,
            r#"{"event":"step_update","step_update":{"conversation_id":"conv-3f8a","step_index":2,"state":"DONE","step_type":"run_command","duration_seconds":1.25}}"#,
            r#"{"event":"step_update","step_update":{"conversation_id":"conv-3f8a","step_index":3,"state":"ACTIVE","step_type":"agent_response","text_delta":"PONG"}}"#,
            r#"{"event":"step_update","step_update":{"conversation_id":"conv-3f8a","step_index":3,"state":"DONE","step_type":"agent_response","text_delta":"\n","duration_seconds":6.67}}"#,
            r#"{"event":"result","result":{"conversation_id":"conv-3f8a","status":"SUCCESS","response":"PONG\n"}}"#,
        ];

        let mut parser = AgyStreamParser::default();
        let mut events = Vec::new();
        for line in ok_lines {
            parser.on_line(line, &mut |ev| events.push(ev.clone()));
        }
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, AgentEvent::SessionReady { .. }))
                .count(),
            1
        );
        assert!(!events.iter().any(|e| matches!(e, AgentEvent::ToolEnd { tool_name, .. } if tool_name == "system_message")));
        assert!(events.iter().any(|e| matches!(e, AgentEvent::ToolStart { tool_name, .. } if tool_name == "run_command")));
        assert!(events.iter().any(|e| matches!(e, AgentEvent::ToolEnd { duration_ms: Some(1250), .. })));

        let parsed = parser.finish(
            ProcessOutcome {
                timed_out: false,
                cancelled: false,
                exit_code: Some(0),
                stderr_tail: String::new(),
                writer_error: None,
            },
            None,
        );
        assert_eq!(parsed.status, TurnStatus::Completed);
        assert_eq!(parsed.native_session_id.as_deref(), Some("conv-3f8a"));
        assert_eq!(parsed.final_text, "PONG\n");

        let mut err_parser = AgyStreamParser::default();
        err_parser.on_line(
            r#"{"event":"result","result":{"conversation_id":"","status":"ERROR","response":"","error":"--effort unsupported"}}"#,
            &mut |_| {},
        );
        let err_parsed = err_parser.finish(
            ProcessOutcome {
                timed_out: false,
                cancelled: false,
                exit_code: Some(1),
                stderr_tail: String::new(),
                writer_error: None,
            },
            None,
        );
        assert_eq!(err_parsed.status, TurnStatus::Failed);
        assert_eq!(
            err_parsed.error_message.as_deref(),
            Some("--effort unsupported")
        );
    }

    #[test]
    fn builds_agy_command_with_attached_prompt_flag_and_optional_effort() {
        let profile = EngineProfile {
            name: "default".to_string(),
            engine: EngineKind::Agy,
            binary: Some(PathBuf::from("/mock/agy")),
            model: None,
            isolated_home: false,
            extra_env: BTreeMap::new(),
        };
        let ctx = LaunchContext {
            session_id: "s1".to_string(),
            member_name: "main".to_string(),
            project_id: "p1".to_string(),
            workspace_mode: WorkspaceMode::Inherit,
            work_dir: PathBuf::from("/repo"),
            extra_dirs: vec![PathBuf::from("/extra")],
            lease_id: None,
            board_path: PathBuf::from("/home/s1/board.jsonl"),
            native_dir: PathBuf::from("/home/s1/native/agy"),
            target: EngineTarget {
                profile_name: profile.name,
                engine: profile.engine,
                binary_hint: profile.binary.unwrap(),
                model: Some("gemini-2.5-pro".to_string()),
                isolated_env: BTreeMap::new(),
            },
            native_session_id: Some("conv-old".to_string()),
            env: BTreeMap::new(),
        };

        let cmd = build_agy_command(
            &ctx,
            &RunOptions {
                prompt: "--leading-dash prompt".to_string(),
                agy_hook_file: Some(PathBuf::from("/home/s1/native/agy/hook-turn-1.json")),
                thinking_level: None,
                ..Default::default()
            },
        );
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(!args.iter().any(|a| a == "--effort"));
        assert!(!args.iter().any(|a| a.contains("context-main")));
        assert!(args.windows(2).any(|w| w == ["--conversation", "conv-old"]));
        assert!(args.windows(2).any(|w| w == ["--add-dir", "/extra"]));
        assert_eq!(args.last().map(String::as_str), Some("-p=--leading-dash prompt"));
        assert!(cmd.get_envs().any(|(k, v)| {
            k == AGY_HOOK_FILE_ENV
                && v.and_then(|s| s.to_str()) == Some("/home/s1/native/agy/hook-turn-1.json")
        }));

        let fallback_cmd = build_agy_command(
            &ctx,
            &RunOptions {
                prompt: "继续".to_string(),
                agy_prompt_prefix: Some("<prior_session_checkpoint>\nT1\n</prior_session_checkpoint>".to_string()),
                ..Default::default()
            },
        );
        let fb_last = fallback_cmd.get_args().last().unwrap().to_string_lossy().into_owned();
        assert!(fb_last.starts_with("-p=<prior_session_checkpoint>"));
        assert!(fb_last.ends_with("\n\n继续"));
    }
}
