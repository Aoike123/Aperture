//! Claude Code CLI (`claude` / `cc`) 适配器：
//! 以 `claude -p --output-format stream-json --verbose` 驱动原生 Claude Code 引擎，
//! 通过标准输入管道无损传递提示词，支持 `CLAUDE_CONFIG_DIR` 号池隔离与 `--resume <id>` 续聊。

use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use serde_json::Value as JsonValue;

use crate::engine::event::{AgentEvent, RunOptions, TurnResult, TurnStatus};
use crate::engine::launch::LaunchContext;
use crate::engine::runner::{
    ParsedTurn, PreparedCommand, ProcessOutcome, StreamParser, derive_failure_message, json_bool,
    json_str, json_str_or, resolve_cli_binary, run_streaming_command, truncate_chars,
};
use crate::engine::switcher::EngineKind;
use crate::infra::process::{CancelHandle, headless_command};

const MAX_PREVIEW_CHARS: usize = 200;

/// 解析 `claude` 可执行文件路径：优先查找 `PATH`，Windows 下兜底常见安装路径。
pub fn resolve_claude_binary(hint: &Path) -> PathBuf {
    let mut fallbacks = Vec::new();
    #[cfg(windows)]
    {
        let raw = hint.to_string_lossy();
        if raw.eq_ignore_ascii_case("claude") || raw.eq_ignore_ascii_case("claude.exe") {
            if let Some(home) = env::var_os("USERPROFILE") {
                fallbacks.push(PathBuf::from(home).join(r".local\bin\claude.exe"));
            }
            if let Some(appdata) = env::var_os("APPDATA") {
                fallbacks.push(PathBuf::from(appdata).join(r"npm\claude.cmd"));
            }
        }
    }
    resolve_cli_binary(hint, &fallbacks)
}

/// 根据 [`LaunchContext`] 与 [`RunOptions`] 组装 Claude Code 无头流式命令。
pub fn build_claude_command(ctx: &LaunchContext, opts: &RunOptions) -> Command {
    let binary = resolve_claude_binary(&ctx.target.binary_hint);
    let mut cmd = headless_command(binary);
    cmd.args(["-p", "--output-format", "stream-json", "--verbose"]);

    if let Some(id) = &ctx.native_session_id {
        cmd.args(["--resume", id]);
    }
    for extra in &ctx.extra_dirs {
        cmd.arg("--add-dir").arg(extra);
    }
    if let Some(model) = opts.model_override.as_ref().or(ctx.target.model.as_ref()) {
        cmd.args(["--model", model]);
    }
    // 仅在降级或显式附带系统背景时走 `--append-system-prompt`，绝不污染用户输入正文。
    if let Some(sys_ctx) = opts
        .system_context
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        cmd.args(["--append-system-prompt", sys_ctx]);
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

/// 在 `ctx` 准备好的 Worktree 与隔离环境中运行一轮 Claude Code 无头流式执行。
pub fn run_claude_turn(
    ctx: &LaunchContext,
    opts: &RunOptions,
    on_event: &mut dyn FnMut(&AgentEvent),
) -> Result<TurnResult, String> {
    run_claude_turn_with_hook(ctx, opts, |_| {}, on_event)
}

/// 运行一轮 `claude -p --output-format stream-json`，并在拉起后通过 `on_spawn` 暴露取消句柄。
pub fn run_claude_turn_with_hook<H>(
    ctx: &LaunchContext,
    opts: &RunOptions,
    on_spawn: H,
    on_event: &mut dyn FnMut(&AgentEvent),
) -> Result<TurnResult, String>
where
    H: FnOnce(CancelHandle),
{
    if ctx.target.engine != EngineKind::Claude {
        return Err(format!(
            "ClaudeAdapter cannot run engine `{}`",
            ctx.target.engine.as_str()
        ));
    }

    if let Some(config_dir) = ctx.env.get("CLAUDE_CONFIG_DIR") {
        fs::create_dir_all(config_dir)
            .map_err(|e| format!("failed to create CLAUDE_CONFIG_DIR {config_dir}: {e}"))?;
    }

    let prepared = PreparedCommand {
        command: build_claude_command(ctx, opts),
        stdin_payload: Some(opts.prompt.as_bytes().to_vec()),
    };
    run_streaming_command(
        prepared,
        opts.timeout,
        ctx.native_session_id.clone(),
        ClaudeStreamParser::default(),
        on_spawn,
        on_event,
    )
}

#[derive(Debug, Default)]
pub(crate) struct ClaudeStreamParser {
    pub native_session_id: Option<String>,
    pub thinking_text: String,
    pub streamed_text: String,
    pub authoritative_text: String,
    pub has_authoritative_text: bool,
    pub error_message: Option<String>,
    pub result_failed: bool,
    active_tools: HashMap<String, (String, Instant)>,
}

impl ClaudeStreamParser {
    fn record_session_id(&mut self, id: &str, on_event: &mut dyn FnMut(&AgentEvent)) {
        let trimmed = id.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.native_session_id.is_none() {
            self.native_session_id = Some(trimmed.to_string());
            on_event(&AgentEvent::SessionReady {
                engine: EngineKind::Claude,
                native_session_id: trimmed.to_string(),
            });
        }
    }
}

impl StreamParser for ClaudeStreamParser {
    fn engine(&self) -> EngineKind {
        EngineKind::Claude
    }

    fn on_line(&mut self, line: &str, on_event: &mut dyn FnMut(&AgentEvent)) {
        apply_claude_event_line(self, line, on_event);
    }

    fn finish(
        mut self,
        outcome: ProcessOutcome,
        fallback_native_id: Option<String>,
    ) -> ParsedTurn {
        if self.error_message.is_none() && !outcome.cancelled {
            if let Some(err) = outcome.writer_error {
                self.error_message = Some(err);
            }
        }

        let status = if outcome.timed_out {
            TurnStatus::TimedOut
        } else if outcome.cancelled {
            TurnStatus::Aborted
        } else if self.result_failed || self.error_message.is_some() || outcome.exit_code != Some(0)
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
                EngineKind::Claude,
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

/// 解析单行 `claude --output-format stream-json --verbose` 事件并更新解析器状态。
pub(crate) fn apply_claude_event_line(
    state: &mut ClaudeStreamParser,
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

    if let Some(sid) = json_str(&val, "session_id") {
        state.record_session_id(sid, on_event);
    }

    match json_str(&val, "type").unwrap_or("") {
        "assistant" => handle_assistant_message(state, &val, on_event),
        "user" => handle_user_tool_results(state, &val, on_event),
        "result" => handle_result_event(state, &val, on_event),
        "error" => {
            let msg = val
                .get("error")
                .and_then(|e| json_str(e, "message").or_else(|| e.as_str()))
                .or_else(|| json_str(&val, "message"))
                .unwrap_or("claude stream error")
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

fn handle_assistant_message(
    state: &mut ClaudeStreamParser,
    val: &JsonValue,
    on_event: &mut dyn FnMut(&AgentEvent),
) {
    let Some(blocks) = val
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(JsonValue::as_array)
    else {
        return;
    };

    for block in blocks {
        match json_str(block, "type").unwrap_or("") {
            "thinking" => {
                if let Some(text) = json_str(block, "thinking")
                    .or_else(|| json_str(block, "text"))
                    .filter(|s| !s.is_empty())
                {
                    state.thinking_text.push_str(text);
                    on_event(&AgentEvent::ThinkingDelta {
                        text: text.to_string(),
                    });
                }
            }
            "text" => {
                if let Some(text) = json_str(block, "text").filter(|s| !s.is_empty()) {
                    state.streamed_text.push_str(text);
                    on_event(&AgentEvent::TextDelta {
                        text: text.to_string(),
                    });
                }
            }
            "tool_use" => {
                let call_id = json_str_or(block, "id", "");
                let tool_name = json_str_or(block, "name", "tool");
                let args_summary = block
                    .get("input")
                    .map(|v| truncate_chars(&v.to_string(), MAX_PREVIEW_CHARS))
                    .unwrap_or_default();
                if !call_id.is_empty() {
                    state
                        .active_tools
                        .insert(call_id.clone(), (tool_name.clone(), Instant::now()));
                }
                on_event(&AgentEvent::ToolStart {
                    call_id,
                    tool_name,
                    args_summary,
                });
            }
            _ => {}
        }
    }
}

fn handle_user_tool_results(
    state: &mut ClaudeStreamParser,
    val: &JsonValue,
    on_event: &mut dyn FnMut(&AgentEvent),
) {
    let Some(blocks) = val
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(JsonValue::as_array)
    else {
        return;
    };

    for block in blocks {
        if json_str(block, "type") != Some("tool_result") {
            continue;
        }
        let call_id = json_str_or(block, "tool_use_id", "");
        let (tool_name, duration_ms) = if let Some((name, started)) = state.active_tools.remove(&call_id)
        {
            (name, Some(started.elapsed().as_millis() as u64))
        } else {
            ("tool".to_string(), None)
        };
        let is_error = json_bool(block, "is_error").unwrap_or(false);
        let output_preview = extract_tool_result_text(block.get("content"));
        on_event(&AgentEvent::ToolEnd {
            call_id,
            tool_name,
            is_error,
            duration_ms,
            output_preview,
        });
    }
}

fn handle_result_event(
    state: &mut ClaudeStreamParser,
    val: &JsonValue,
    on_event: &mut dyn FnMut(&AgentEvent),
) {
    let is_err = json_bool(val, "is_error") == Some(true)
        || json_str(val, "subtype").is_some_and(|s| s.starts_with("error"));

    if is_err {
        state.result_failed = true;
        let msg = val
            .get("errors")
            .and_then(JsonValue::as_array)
            .and_then(|arr| arr.first())
            .and_then(JsonValue::as_str)
            .or_else(|| json_str(val, "error"))
            .or_else(|| json_str(val, "result"))
            .unwrap_or("claude execution failed")
            .trim()
            .to_string();
        if !msg.is_empty() {
            state.error_message = Some(msg.clone());
            on_event(&AgentEvent::Error { message: msg });
        }
        return;
    }

    if let Some(result_text) = json_str(val, "result").filter(|s| !s.is_empty()) {
        state.authoritative_text = result_text.to_string();
        state.has_authoritative_text = true;
    }
}

fn extract_tool_result_text(content: Option<&JsonValue>) -> String {
    let Some(val) = content else {
        return String::new();
    };
    if let Some(s) = val.as_str() {
        return truncate_chars(s, MAX_PREVIEW_CHARS);
    }
    if let Some(arr) = val.as_array() {
        let texts: Vec<&str> = arr.iter().filter_map(|b| json_str(b, "text")).collect();
        if !texts.is_empty() {
            return truncate_chars(&texts.join("\n"), MAX_PREVIEW_CHARS);
        }
    }
    truncate_chars(&val.to_string(), MAX_PREVIEW_CHARS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::switcher::EngineTarget;
    use crate::session::WorkspaceMode;
    use std::collections::BTreeMap;

    #[test]
    fn parses_claude_stream_json_lifecycle_and_errors() {
        let ok_lines = [
            r#"{"type":"system","subtype":"init","session_id":"cc-sess-404","cwd":"D:\\repo"}"#,
            r#"{"type":"assistant","session_id":"cc-sess-404","message":{"id":"m1","role":"assistant","content":[{"type":"thinking","thinking":"分析依赖"},{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"cargo test"}}]}}"#,
            r#"{"type":"user","session_id":"cc-sess-404","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"all passed","is_error":false}]}}"#,
            r#"{"type":"assistant","session_id":"cc-sess-404","message":{"id":"m2","role":"assistant","content":[{"type":"text","text":"Claude已完成验证"}]}}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"session_id":"cc-sess-404","result":"Claude已完成验证"}"#,
        ];

        let mut parser = ClaudeStreamParser::default();
        let mut events = Vec::new();
        for line in ok_lines {
            parser.on_line(line, &mut |ev| events.push(ev.clone()));
        }
        assert!(events.iter().any(|e| matches!(e, AgentEvent::SessionReady { engine: EngineKind::Claude, native_session_id } if native_session_id == "cc-sess-404")));
        assert!(events.iter().any(|e| matches!(e, AgentEvent::ToolStart { tool_name, .. } if tool_name == "Bash")));
        assert!(events.iter().any(|e| matches!(e, AgentEvent::ToolEnd { tool_name, is_error: false, .. } if tool_name == "Bash")));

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
        assert_eq!(parsed.native_session_id.as_deref(), Some("cc-sess-404"));
        assert_eq!(parsed.thinking_text, "分析依赖");
        assert_eq!(parsed.final_text, "Claude已完成验证");

        let mut err_parser = ClaudeStreamParser::default();
        err_parser.on_line(
            r#"{"type":"result","subtype":"error_during_execution","is_error":true,"errors":["auth expired"]}"#,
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
        assert_eq!(err_parsed.error_message.as_deref(), Some("auth expired"));
    }

    #[test]
    fn builds_claude_resume_command_with_add_dir_and_append_system() {
        let ctx = LaunchContext {
            session_id: "s1".into(),
            member_name: "main".into(),
            project_id: "p1".into(),
            workspace_mode: WorkspaceMode::Share,
            work_dir: PathBuf::from("/wt/main"),
            extra_dirs: vec![PathBuf::from("/shared/api")],
            lease_id: Some("wt-1".into()),
            board_path: PathBuf::from("/home/s1/board.jsonl"),
            native_dir: PathBuf::from("/home/s1/native/claude"),
            target: EngineTarget {
                profile_name: "acct-1".into(),
                engine: EngineKind::Claude,
                binary_hint: PathBuf::from("/mock/claude"),
                model: Some("claude-sonnet-4-5".into()),
                isolated_env: BTreeMap::new(),
            },
            native_session_id: Some("cc-prev-id".into()),
            env: BTreeMap::new(),
        };
        let cmd = build_claude_command(
            &ctx,
            &RunOptions {
                prompt: "继续重构".into(),
                system_context: Some("系统降级摘要".into()),
                ..Default::default()
            },
        );
        let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(args.windows(2).any(|w| w == ["--output-format", "stream-json"]));
        assert!(args.contains(&"--verbose".to_string()));
        assert!(args.windows(2).any(|w| w == ["--resume", "cc-prev-id"]));
        assert!(args.windows(2).any(|w| w == ["--add-dir", "/shared/api"]));
        assert!(args.windows(2).any(|w| w == ["--model", "claude-sonnet-4-5"]));
        assert!(args.windows(2).any(|w| w == ["--append-system-prompt", "系统降级摘要"]));
    }
}
