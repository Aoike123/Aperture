//! Pi CLI 适配器：以 `--mode json` 驱动干净的 API 协议引擎，
//! 通过标准输入管道无损传递提示词，逐行解析 JSONL 事件流并由 Job Object 托管整棵进程树。

use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};

use serde_json::Value as JsonValue;

use crate::engine::event::{AgentEvent, RunOptions, TurnResult, TurnStatus};
use crate::engine::launch::LaunchContext;
use crate::engine::switcher::EngineKind;
use crate::infra::process::{CancelHandle, ManagedChild};

const MAX_STDERR_TAIL_BYTES: usize = 8192;
const MAX_PREVIEW_CHARS: usize = 200;

/// 解析 `pi` 可执行文件路径：优先按 `PATH` 查找，Windows 下额外兜底 `~/.pi/agent/bin/pi.cmd`。
pub fn resolve_pi_binary(hint: &Path) -> PathBuf {
    let raw = hint.to_string_lossy();
    if hint.is_absolute() || raw.contains('\\') || raw.contains('/') {
        return hint.to_path_buf();
    }
    if let Some(found) = find_in_path(hint) {
        return found;
    }
    #[cfg(windows)]
    if raw.eq_ignore_ascii_case("pi") || raw.eq_ignore_ascii_case("pi.cmd") {
        if let Some(home) = env::var_os("USERPROFILE") {
            let candidate = PathBuf::from(home).join(".pi/agent/bin/pi.cmd");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    hint.to_path_buf()
}

fn find_in_path(name: &Path) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    env::split_paths(&path_var)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// 根据 [`LaunchContext`] 与 [`RunOptions`] 组装 `pi --mode json` 启动命令。
pub fn build_pi_command(ctx: &LaunchContext, opts: &RunOptions) -> Command {
    let binary = resolve_pi_binary(&ctx.target.binary_hint);
    let mut cmd = Command::new(binary);
    cmd.args(["--mode", "json"]);

    if let Some(id) = &ctx.native_session_id {
        cmd.args(["--session-id", id]);
    }
    if let Some(model) = opts.model_override.as_ref().or(ctx.target.model.as_ref()) {
        cmd.args(["--model", model]);
    }
    if let Some(thinking) = &opts.thinking_level {
        cmd.args(["--thinking", thinking]);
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

    let mut cmd = build_pi_command(ctx, opts);
    let mut child = ManagedChild::spawn(&mut cmd)?;
    let cancel_handle = child.cancel_handle();
    on_spawn(cancel_handle.clone());

    let mut stdin = child
        .take_stdin()
        .ok_or_else(|| "missing piped stdin on pi child".to_string())?;
    let stdout = child
        .take_stdout()
        .ok_or_else(|| "missing piped stdout on pi child".to_string())?;
    let stderr = child
        .take_stderr()
        .ok_or_else(|| "missing piped stderr on pi child".to_string())?;

    // 启动可选超时看门狗线程：到期未结束时直接强杀整个进程树。
    let timed_out = Arc::new(Mutex::new(false));
    let done_signal = Arc::new((Mutex::new(false), Condvar::new()));
    let watchdog = opts.timeout.map(|dur| {
        let cancel_clone = cancel_handle.clone();
        let timed_out_clone = Arc::clone(&timed_out);
        let done_clone = Arc::clone(&done_signal);
        std::thread::spawn(move || {
            let (lock, cvar) = &*done_clone;
            let guard = lock.lock().unwrap();
            let (guard, wait_res) = cvar.wait_timeout_while(guard, dur, |done| !*done).unwrap();
            if !*guard && wait_res.timed_out() {
                if let Ok(mut t) = timed_out_clone.lock() {
                    *t = true;
                }
                cancel_clone.cancel();
            }
        })
    });

    // 通过独立线程把完整提示词写入 stdin 并关闭写入端（EOF），避开 .cmd 参数转义与长度限制。
    let prompt_bytes = opts.prompt.as_bytes().to_vec();
    let writer_handle = std::thread::spawn(move || -> Result<(), String> {
        if !prompt_bytes.is_empty() {
            stdin
                .write_all(&prompt_bytes)
                .map_err(|e| format!("failed writing prompt to pi stdin: {e}"))?;
        }
        stdin
            .flush()
            .map_err(|e| format!("failed flushing pi stdin: {e}"))?;
        Ok(())
    });

    // 持续抽干 stderr 并只保留尾部片段，防止 stderr 缓冲区写满阻塞子进程。
    let stderr_handle = std::thread::spawn(move || read_stderr_tail(stderr));

    // 按严格 LF（`\n`）逐行消费 stdout 的 JSONL 事件流（遵循 Pi docs/json.md 规范）。
    let mut state = PiStreamState::default();
    let mut reader = BufReader::new(stdout);
    let mut line_buf = Vec::new();
    loop {
        line_buf.clear();
        let read_bytes = reader
            .read_until(b'\n', &mut line_buf)
            .map_err(|e| format!("failed reading pi stdout: {e}"))?;
        if read_bytes == 0 {
            break;
        }
        if line_buf.last() == Some(&b'\n') {
            line_buf.pop();
        }
        if line_buf.last() == Some(&b'\r') {
            line_buf.pop();
        }
        let line = String::from_utf8_lossy(&line_buf);
        apply_pi_event_line(&mut state, &line, on_event);
    }

    let status = child.wait()?;
    {
        let (lock, cvar) = &*done_signal;
        if let Ok(mut done) = lock.lock() {
            *done = true;
            cvar.notify_all();
        }
    }
    if let Some(handle) = watchdog {
        let _ = handle.join();
    }
    if let Ok(Err(err)) = writer_handle.join() {
        if state.assistant_error.is_none() && !cancel_handle.is_cancelled() {
            state.assistant_error = Some(err);
        }
    }
    let stderr_tail = stderr_handle.join().unwrap_or_default();

    let exit_code = status.code();
    let was_timed_out = timed_out.lock().map(|g| *g).unwrap_or(false);
    let was_cancelled = cancel_handle.is_cancelled();
    let turn_status = resolve_turn_status(was_timed_out, was_cancelled, &state, exit_code);

    let final_text = if state.has_authoritative_text {
        state.authoritative_text
    } else {
        state.streamed_text
    };
    let error_message = if turn_status == TurnStatus::Failed && state.assistant_error.is_none() {
        Some(derive_failure_message(exit_code, &stderr_tail))
    } else {
        state.assistant_error
    };
    let native_session_id = state.native_session_id.or_else(|| ctx.native_session_id.clone());

    on_event(&AgentEvent::TurnCompleted {
        status: turn_status,
        final_text: final_text.clone(),
        native_session_id: native_session_id.clone(),
        error_message: error_message.clone(),
    });

    Ok(TurnResult {
        engine: EngineKind::Pi,
        status: turn_status,
        native_session_id,
        final_text,
        thinking_text: state.thinking_text,
        error_message,
        exit_code,
        stderr_tail,
    })
}

fn read_stderr_tail(mut stderr: impl Read) -> String {
    let mut collected = Vec::new();
    let mut chunk = [0u8; 2048];
    while let Ok(n) = stderr.read(&mut chunk) {
        if n == 0 {
            break;
        }
        collected.extend_from_slice(&chunk[..n]);
        if collected.len() > MAX_STDERR_TAIL_BYTES * 2 {
            let drain_to = collected.len() - MAX_STDERR_TAIL_BYTES;
            collected.drain(..drain_to);
        }
    }
    if collected.len() > MAX_STDERR_TAIL_BYTES {
        let start = collected.len() - MAX_STDERR_TAIL_BYTES;
        String::from_utf8_lossy(&collected[start..]).into_owned()
    } else {
        String::from_utf8_lossy(&collected).into_owned()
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

fn derive_failure_message(exit_code: Option<i32>, stderr_tail: &str) -> String {
    let trimmed = stderr_tail.trim();
    if !trimmed.is_empty() {
        return truncate_chars(trimmed, 500);
    }
    match exit_code {
        Some(code) => format!("pi exited with status {code}"),
        None => "pi terminated by signal".to_string(),
    }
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
    let Some(event_type) = get_str(&val, "type") else {
        return;
    };

    match event_type {
        "session" => {
            if let Some(id) = get_str(&val, "id") {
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
            call_id: str_or(&val, "toolCallId", ""),
            tool_name: str_or(&val, "toolName", "unknown"),
            args_summary: val
                .get("args")
                .map(|a| truncate_chars(&a.to_string(), MAX_PREVIEW_CHARS))
                .unwrap_or_default(),
        }),
        "tool_execution_update" => on_event(&AgentEvent::ToolUpdate {
            call_id: str_or(&val, "toolCallId", ""),
            tool_name: str_or(&val, "toolName", "unknown"),
            output_preview: val.get("partialResult").map(extract_tool_result_preview).unwrap_or_default(),
        }),
        "tool_execution_end" => on_event(&AgentEvent::ToolEnd {
            call_id: str_or(&val, "toolCallId", ""),
            tool_name: str_or(&val, "toolName", "unknown"),
            is_error: get_bool(&val, "isError").unwrap_or(false),
            duration_ms: get_u64(&val, "durationMs"),
            output_preview: val.get("result").map(extract_tool_result_preview).unwrap_or_default(),
        }),
        "auto_retry_start" => on_event(&AgentEvent::Retry {
            attempt: get_u64(&val, "attempt").unwrap_or(1),
            max_attempts: get_u64(&val, "maxAttempts"),
            message: str_or(&val, "errorMessage", "retrying"),
        }),
        "auto_retry_end" if get_bool(&val, "success") == Some(false) => {
            let message = str_or(&val, "finalError", "auto retry exhausted");
            state.assistant_error = Some(message.clone());
            on_event(&AgentEvent::Error { message });
        }
        "agent_settled" if get_bool(&val, "aborted") == Some(true) => {
            state.settled_aborted = true;
        }
        _ => {}
    }
}

fn get_str<'a>(val: &'a JsonValue, key: &str) -> Option<&'a str> {
    val.get(key).and_then(JsonValue::as_str)
}

fn get_bool(val: &JsonValue, key: &str) -> Option<bool> {
    val.get(key).and_then(JsonValue::as_bool)
}

fn get_u64(val: &JsonValue, key: &str) -> Option<u64> {
    val.get(key).and_then(JsonValue::as_u64)
}

fn str_or(val: &JsonValue, key: &str, fallback: &str) -> String {
    get_str(val, key).unwrap_or(fallback).to_string()
}

fn handle_message_update(
    state: &mut PiStreamState,
    val: &JsonValue,
    on_event: &mut dyn FnMut(&AgentEvent),
) {
    let Some(inner) = val.get("assistantMessageEvent") else {
        return;
    };
    match get_str(inner, "type") {
        Some("thinking_delta") => {
            if let Some(delta) = get_str(inner, "delta") {
                state.thinking_text.push_str(delta);
                on_event(&AgentEvent::ThinkingDelta { text: delta.to_string() });
            }
        }
        Some("text_delta") => {
            if let Some(delta) = get_str(inner, "delta") {
                state.streamed_text.push_str(delta);
                on_event(&AgentEvent::TextDelta { text: delta.to_string() });
            }
        }
        Some("error") => {
            let message = get_str(inner, "error")
                .or_else(|| inner.get("error").and_then(|e| get_str(e, "errorMessage")))
                .or_else(|| get_str(inner, "reason"))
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
    if get_str(msg, "role") != Some("assistant") {
        return;
    }
    if let Some(text) = extract_assistant_text(msg) {
        state.authoritative_text = text;
        state.has_authoritative_text = true;
    }
    if let Some(reason) = get_str(msg, "stopReason") {
        state.stop_reason = Some(reason.to_string());
    }
    if let Some(err) = get_str(msg, "errorMessage") {
        if !err.is_empty() {
            state.assistant_error = Some(err.to_string());
            on_event(&AgentEvent::Error { message: err.to_string() });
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
        if get_str(block, "type") == Some("text") {
            if let Some(text) = get_str(block, "text") {
                combined.push_str(text);
                found = true;
            }
        }
    }
    if found { Some(combined) } else { None }
}

fn extract_tool_result_preview(result: &JsonValue) -> String {
    if let Some(blocks) = result.get("content").and_then(JsonValue::as_array) {
        let texts: Vec<&str> = blocks.iter().filter_map(|b| get_str(b, "text")).collect();
        if !texts.is_empty() {
            return truncate_chars(&texts.join("\n"), MAX_PREVIEW_CHARS);
        }
    }
    truncate_chars(&result.to_string(), MAX_PREVIEW_CHARS)
}

/// 按 Unicode 字符边界安全截断文本，避免截断多字节中文字符造成 panic。
fn truncate_chars(raw: &str, max_chars: usize) -> String {
    let mut iter = raw.chars();
    let prefix: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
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
}
