//! Codex CLI 适配器：以 `codex exec --json` 驱动 OpenAI Codex 原生引擎，
//! 通过标准输入管道（`-`）无损传递提示词，逐行解析 JSONL 事件流并托管进程树。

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
    ParsedTurn, PreparedCommand, ProcessOutcome, StreamParser, derive_failure_message,
    emit_incremental_text, json_bool, json_str, json_str_or, resolve_cli_binary,
    run_streaming_command, truncate_chars,
};
use crate::engine::switcher::EngineKind;
use crate::infra::process::{CancelHandle, headless_command};

const MAX_PREVIEW_CHARS: usize = 200;

/// 解析 `codex` 可执行文件路径：优先查找 `PATH`，Windows 下兜底常见 nvm/npm 安装位置。
pub fn resolve_codex_binary(hint: &Path) -> PathBuf {
    let mut fallbacks = Vec::new();
    #[cfg(windows)]
    {
        let raw = hint.to_string_lossy();
        if raw.eq_ignore_ascii_case("codex") || raw.eq_ignore_ascii_case("codex.exe") {
            if let Some(local) = env::var_os("LOCALAPPDATA") {
                fallbacks.push(PathBuf::from(local).join(r"Author Software\nvm\.nodejs\codex.exe"));
            }
            if let Some(appdata) = env::var_os("APPDATA") {
                fallbacks.push(PathBuf::from(appdata).join(r"npm\codex.cmd"));
            }
        }
    }
    resolve_cli_binary(hint, &fallbacks)
}

/// 根据 [`LaunchContext`] 与 [`RunOptions`] 组装 `codex exec` 启动命令。
pub fn build_codex_command(ctx: &LaunchContext, opts: &RunOptions) -> Command {
    let binary = resolve_codex_binary(&ctx.target.binary_hint);
    let mut cmd = headless_command(binary);
    cmd.arg("exec");
    cmd.arg("--cd").arg(&ctx.work_dir);
    for extra in &ctx.extra_dirs {
        cmd.arg("--add-dir").arg(extra);
    }
    cmd.args(["--skip-git-repo-check", "--json"]);

    if let Some(model) = opts.model_override.as_ref().or(ctx.target.model.as_ref()) {
        cmd.args(["--model", model]);
    }
    if let Some(thinking) = &opts.thinking_level {
        let trimmed = thinking.trim();
        if !trimmed.is_empty() {
            let escaped = serde_json::to_string(trimmed)
                .unwrap_or_else(|_| format!("\"{}\"", trimmed.replace('"', "\\\"")));
            cmd.args(["-c", &format!("model_reasoning_effort={escaped}")]);
        }
    }
    // 跨槽位上下文严格走 Codex 原生 `developer` 角色通道，绝不污染 `stdin` 用户原话。
    if let Some(sys_ctx) = opts
        .system_context
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Ok(escaped) = serde_json::to_string(sys_ctx) {
            cmd.args(["-c", &format!("developer_instructions={escaped}")]);
        }
    }
    if !opts.extra_args.is_empty() {
        cmd.args(&opts.extra_args);
    }
    if let Some(id) = &ctx.native_session_id {
        cmd.args(["resume", id]);
    }
    // 统一通过 `-` 从 stdin 读取 Prompt，规避命令行长度限制与特殊字符转义问题。
    cmd.arg("-");

    cmd.current_dir(&ctx.work_dir);
    cmd.envs(&ctx.env);
    cmd.stdin(Stdio::piped());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd
}

/// 在 `ctx` 准备好的工作目录与隔离环境中运行一轮 `codex exec --json`。
pub fn run_codex_turn(
    ctx: &LaunchContext,
    opts: &RunOptions,
    on_event: &mut dyn FnMut(&AgentEvent),
) -> Result<TurnResult, String> {
    run_codex_turn_with_hook(ctx, opts, |_| {}, on_event)
}

/// 运行一轮 `codex exec --json`，并在子进程启动后立即通过 `on_spawn` 暴露取消句柄。
pub fn run_codex_turn_with_hook<H>(
    ctx: &LaunchContext,
    opts: &RunOptions,
    on_spawn: H,
    on_event: &mut dyn FnMut(&AgentEvent),
) -> Result<TurnResult, String>
where
    H: FnOnce(CancelHandle),
{
    if ctx.target.engine != EngineKind::Codex {
        return Err(format!(
            "CodexAdapter cannot run engine `{}`",
            ctx.target.engine.as_str()
        ));
    }

    if let Some(codex_home) = ctx.env.get("CODEX_HOME") {
        fs::create_dir_all(codex_home)
            .map_err(|e| format!("failed to create CODEX_HOME {codex_home}: {e}"))?;
    }

    let prepared = PreparedCommand {
        command: build_codex_command(ctx, opts),
        stdin_payload: Some(opts.prompt.as_bytes().to_vec()),
    };
    run_streaming_command(
        prepared,
        opts.timeout,
        ctx.native_session_id.clone(),
        CodexStreamParser::default(),
        on_spawn,
        on_event,
    )
}

#[derive(Debug, Default)]
pub(crate) struct CodexStreamParser {
    pub native_session_id: Option<String>,
    pub thinking_text: String,
    pub streamed_text: String,
    pub authoritative_text: String,
    pub has_authoritative_text: bool,
    pub error_message: Option<String>,
    pub turn_completed: bool,
    item_start_times: HashMap<String, Instant>,
    item_seen_text: HashMap<String, String>,
}

impl StreamParser for CodexStreamParser {
    fn engine(&self) -> EngineKind {
        EngineKind::Codex
    }

    fn on_line(&mut self, line: &str, on_event: &mut dyn FnMut(&AgentEvent)) {
        apply_codex_event_line(self, line, on_event);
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
        } else if self.error_message.is_some() || outcome.exit_code != Some(0) {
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
                EngineKind::Codex,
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

/// 解析单行 `codex exec --json` 事件并更新解析器状态。
pub(crate) fn apply_codex_event_line(
    state: &mut CodexStreamParser,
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
    let Some(event_type) = json_str(&val, "type") else {
        return;
    };

    match event_type {
        "thread.started" => {
            if let Some(id) = json_str(&val, "thread_id") {
                let id = id.trim();
                if !id.is_empty() {
                    state.native_session_id = Some(id.to_string());
                    on_event(&AgentEvent::SessionReady {
                        engine: EngineKind::Codex,
                        native_session_id: id.to_string(),
                    });
                }
            }
        }
        "turn.completed" => {
            state.turn_completed = true;
        }
        "turn.failed" => {
            let message = val
                .get("error")
                .and_then(|e| json_str(e, "message"))
                .or_else(|| json_str(&val, "message"))
                .unwrap_or("codex turn failed")
                .trim()
                .to_string();
            state.error_message = Some(message.clone());
            on_event(&AgentEvent::Error { message });
        }
        "error" => {
            let msg = json_str(&val, "message").unwrap_or("").trim();
            if msg.is_empty() {
                return;
            }
            if msg.starts_with("Reconnecting...") {
                let (attempt, max_attempts) = parse_reconnect_counts(msg);
                on_event(&AgentEvent::Retry {
                    attempt,
                    max_attempts,
                    message: msg.to_string(),
                });
            } else {
                state.error_message = Some(msg.to_string());
                on_event(&AgentEvent::Error {
                    message: msg.to_string(),
                });
            }
        }
        "item.started" | "item.updated" | "item.completed" => {
            let Some(item) = val.get("item") else {
                return;
            };
            handle_item_event(state, event_type, item, on_event);
        }
        _ => {}
    }
}

fn handle_item_event(
    state: &mut CodexStreamParser,
    event_type: &str,
    item: &JsonValue,
    on_event: &mut dyn FnMut(&AgentEvent),
) {
    let item_type = json_str(item, "type").unwrap_or("").trim();
    let item_id = json_str(item, "id").unwrap_or("").trim().to_string();

    match event_type {
        "item.started" => {
            if !item_id.is_empty() {
                state.item_start_times.insert(item_id.clone(), Instant::now());
            }
            if let Some((tool_name, args_summary)) = extract_tool_start_info(item, item_type) {
                on_event(&AgentEvent::ToolStart {
                    call_id: item_id,
                    tool_name,
                    args_summary,
                });
            }
        }
        "item.updated" => {
            let text = json_str(item, "text").unwrap_or("");
            emit_item_text_delta(state, item_id, item_type, text, on_event);
        }
        "item.completed" => {
            let duration_ms = if item_id.is_empty() {
                None
            } else {
                state
                    .item_start_times
                    .remove(&item_id)
                    .map(|t| t.elapsed().as_millis() as u64)
            };
            handle_item_completed(state, item_id, item_type, item, duration_ms, on_event);
        }
        _ => {}
    }
}

fn emit_item_text_delta(
    state: &mut CodexStreamParser,
    item_id: String,
    item_type: &str,
    text: &str,
    on_event: &mut dyn FnMut(&AgentEvent),
) {
    match item_type {
        "reasoning" => {
            let seen = state.item_seen_text.entry(item_id).or_default();
            emit_incremental_text(seen, text, &mut |delta| {
                state.thinking_text.push_str(delta);
                on_event(&AgentEvent::ThinkingDelta { text: delta.to_string() });
            });
        }
        "agent_message" => {
            let seen = state.item_seen_text.entry(item_id).or_default();
            emit_incremental_text(seen, text, &mut |delta| {
                state.streamed_text.push_str(delta);
                on_event(&AgentEvent::TextDelta { text: delta.to_string() });
            });
        }
        _ => {}
    }
}

fn handle_item_completed(
    state: &mut CodexStreamParser,
    item_id: String,
    item_type: &str,
    item: &JsonValue,
    duration_ms: Option<u64>,
    on_event: &mut dyn FnMut(&AgentEvent),
) {
    match item_type {
        "reasoning" | "agent_message" => {
            let text = json_str(item, "text").unwrap_or("");
            emit_item_text_delta(state, item_id, item_type, text, on_event);
            if item_type == "agent_message"
                && json_str(item, "phase") != Some("commentary")
                && !text.is_empty()
            {
                state.authoritative_text = text.to_string();
                state.has_authoritative_text = true;
            }
        }
        "error" => {
            let msg = json_str(item, "message").unwrap_or("").trim();
            if msg.is_empty() {
                return;
            }
            // Codex CLI 启动时常会发送实验特性提醒，其 type 为 error 但并非失败，必须按警告处理。
            if msg.starts_with("Under-development features enabled:") {
                on_event(&AgentEvent::Warning { message: msg.to_string() });
            } else {
                state.error_message = Some(msg.to_string());
                on_event(&AgentEvent::Error { message: msg.to_string() });
            }
        }
        _ => {
            if let Some((tool_name, is_error, output_preview)) = extract_tool_end_info(item, item_type) {
                on_event(&AgentEvent::ToolEnd {
                    call_id: item_id,
                    tool_name,
                    is_error,
                    duration_ms,
                    output_preview,
                });
            }
        }
    }
}

fn mcp_tool_name(item: &JsonValue) -> String {
    let server = json_str(item, "server").unwrap_or("");
    let tool = json_str(item, "tool").unwrap_or("mcp_tool_call");
    if server.is_empty() { tool.to_string() } else { format!("{server}:{tool}") }
}

fn web_search_query(item: &JsonValue) -> &str {
    json_str(item, "query")
        .or_else(|| item.get("action").and_then(|a| json_str(a, "query")))
        .unwrap_or("")
}

fn extract_tool_start_info(item: &JsonValue, item_type: &str) -> Option<(String, String)> {
    match item_type {
        "command_execution" => Some((
            "command_execution".to_string(),
            truncate_chars(json_str(item, "command").unwrap_or(""), MAX_PREVIEW_CHARS),
        )),
        "mcp_tool_call" => Some((
            mcp_tool_name(item),
            item.get("arguments")
                .map(|v| truncate_chars(&v.to_string(), MAX_PREVIEW_CHARS))
                .unwrap_or_default(),
        )),
        "web_search" => Some((
            "web_search".to_string(),
            truncate_chars(web_search_query(item), MAX_PREVIEW_CHARS),
        )),
        "file_change" => Some((
            "file_change".to_string(),
            truncate_chars(&format_file_changes(item), MAX_PREVIEW_CHARS),
        )),
        "collab_tool_call" => {
            let title = json_str(item, "agent_title")
                .or_else(|| json_str(item, "prompt"))
                .or_else(|| json_str(item, "tool"))
                .unwrap_or("subagent");
            Some(("subagent".to_string(), truncate_chars(title, MAX_PREVIEW_CHARS)))
        }
        _ => None,
    }
}

fn extract_tool_end_info(item: &JsonValue, item_type: &str) -> Option<(String, bool, String)> {
    match item_type {
        "command_execution" => {
            let is_error = item.get("exit_code").and_then(JsonValue::as_i64).is_some_and(|c| c != 0);
            let preview = truncate_chars(json_str(item, "aggregated_output").unwrap_or(""), MAX_PREVIEW_CHARS);
            Some(("command_execution".to_string(), is_error, preview))
        }
        "file_change" => Some((
            "file_change".to_string(),
            json_str(item, "status") == Some("failed"),
            truncate_chars(&format_file_changes(item), MAX_PREVIEW_CHARS),
        )),
        "mcp_tool_call" => {
            let result = item.get("result");
            let has_err = item.get("error").is_some_and(|v| !v.is_null())
                || result.and_then(|r| json_bool(r, "isError")) == Some(true)
                || json_str(item, "status") == Some("failed");
            Some((mcp_tool_name(item), has_err, extract_mcp_result_preview(item, result)))
        }
        "web_search" => Some((
            "web_search".to_string(),
            json_str(item, "status") == Some("failed"),
            truncate_chars(web_search_query(item), MAX_PREVIEW_CHARS),
        )),
        "collab_tool_call" => Some((
            "subagent".to_string(),
            json_str(item, "status") == Some("failed"),
            json_str(item, "tool").unwrap_or("subagent").to_string(),
        )),
        _ => None,
    }
}

fn extract_mcp_result_preview(item: &JsonValue, result: Option<&JsonValue>) -> String {
    if let Some(err) = item.get("error") {
        let msg = json_str(err, "message").or_else(|| err.as_str()).unwrap_or("");
        if !msg.is_empty() {
            return truncate_chars(msg, MAX_PREVIEW_CHARS);
        }
    }
    if let Some(blocks) = result
        .and_then(|r| r.get("content"))
        .and_then(JsonValue::as_array)
    {
        let texts: Vec<&str> = blocks.iter().filter_map(|b| json_str(b, "text")).collect();
        if !texts.is_empty() {
            return truncate_chars(&texts.join("\n"), MAX_PREVIEW_CHARS);
        }
    }
    result
        .map(|r| truncate_chars(&r.to_string(), MAX_PREVIEW_CHARS))
        .unwrap_or_default()
}

fn format_file_changes(item: &JsonValue) -> String {
    let Some(changes) = item.get("changes").and_then(JsonValue::as_array) else {
        return String::new();
    };
    changes
        .iter()
        .filter_map(|entry| {
            let kind = json_str_or(entry, "kind", "update");
            let path = json_str(entry, "path")?.trim();
            if path.is_empty() {
                None
            } else {
                Some(format!("{kind} {path}"))
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn parse_reconnect_counts(msg: &str) -> (u64, Option<u64>) {
    for token in msg.split_whitespace() {
        if let Some((a, b)) = token.split_once('/') {
            if let Ok(attempt) = a.parse::<u64>() {
                return (attempt, b.parse::<u64>().ok());
            }
        }
    }
    (1, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::switcher::EngineTarget;
    use crate::session::WorkspaceMode;
    use std::collections::BTreeMap;

    #[test]
    fn parses_codex_jsonl_and_ignores_under_dev_feature_warning() {
        let lines = [
            r#"{"type":"thread.started","thread_id":"thr-1001"}"#,
            r#"{"type":"item.completed","item":{"id":"i0","type":"error","message":"Under-development features enabled: multi_agent. Under-development features are incomplete and may behave unpredictably."}}"#,
            r#"{"type":"error","message":"Reconnecting... 2/5"}"#,
            r#"{"type":"item.updated","item":{"id":"r1","type":"reasoning","text":"先看"}}"#,
            r#"{"type":"item.completed","item":{"id":"r1","type":"reasoning","text":"先看目录"}}"#,
            r#"{"type":"item.started","item":{"id":"c1","type":"command_execution","command":"git status"}}"#,
            r#"{"type":"item.completed","item":{"id":"c1","type":"command_execution","command":"git status","aggregated_output":"clean","exit_code":0}}"#,
            r#"{"type":"item.updated","item":{"id":"m1","type":"agent_message","text":"全部"}}"#,
            r#"{"type":"item.completed","item":{"id":"m1","type":"agent_message","phase":"final_answer","text":"全部正常"}}"#,
            r#"{"type":"turn.completed"}"#,
        ];
        let mut parser = CodexStreamParser::default();
        let mut events = Vec::new();
        for line in lines {
            parser.on_line(line, &mut |ev| events.push(ev.clone()));
        }
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Warning { .. })));
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Retry { attempt: 2, max_attempts: Some(5), .. })));
        assert!(events.iter().any(|e| matches!(e, AgentEvent::ToolStart { tool_name, .. } if tool_name == "command_execution")));
        assert!(events.iter().any(|e| matches!(e, AgentEvent::ToolEnd { is_error: false, .. })));

        let parsed = parser.finish(ProcessOutcome {
            timed_out: false, cancelled: false, exit_code: Some(0),
            stderr_tail: String::new(), writer_error: None,
        }, None);
        assert_eq!(parsed.status, TurnStatus::Completed);
        assert_eq!(parsed.native_session_id.as_deref(), Some("thr-1001"));
        assert_eq!(parsed.thinking_text, "先看目录");
        assert_eq!(parsed.final_text, "全部正常");
    }

    #[test]
    fn builds_codex_resume_command_with_extra_dirs_before_subcommand() {
        let ctx = LaunchContext {
            session_id: "s1".into(), member_name: "main".into(), project_id: "p1".into(),
            workspace_mode: WorkspaceMode::Share, work_dir: PathBuf::from("/wt/main"),
            extra_dirs: vec![PathBuf::from("/shared/api")], lease_id: Some("wt-1".into()),
            board_path: PathBuf::from("/home/s1/board.jsonl"),
            native_dir: PathBuf::from("/home/s1/native/codex"),
            target: EngineTarget {
                profile_name: "default".into(), engine: EngineKind::Codex,
                binary_hint: PathBuf::from("/mock/codex"), model: None,
                isolated_env: BTreeMap::new(),
            },
            native_session_id: Some("thr-prev".into()), env: BTreeMap::new(),
        };
        let cmd = build_codex_command(&ctx, &RunOptions {
            prompt: "继续".into(), thinking_level: Some("medium".into()),
            system_context: Some("第一行 \"引用\"\n第二行".into()), ..Default::default()
        });
        let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        let add_pos = args.iter().position(|a| a == "--add-dir").unwrap();
        let dev_pos = args.iter().position(|a| a.starts_with("developer_instructions=")).unwrap();
        let resume_pos = args.iter().position(|a| a == "resume").unwrap();
        assert!(add_pos < resume_pos && dev_pos < resume_pos);
        assert!(args[dev_pos].contains("\\\"引用\\\"\\n第二行"));
        assert_eq!(args[resume_pos + 1], "thr-prev");
        assert_eq!(args.last().map(String::as_str), Some("-"));
    }
}
