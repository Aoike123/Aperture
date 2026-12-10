//! 公共流式子进程执行器与多引擎统一分发入口：
//! 封装 Job Object 进程树托管、超时看门狗、stdin 管道写入、stderr 尾部抽干及逐行 JSONL 解析循环，
//! 供 `pi` / `codex` / `agy` / `claude` 四个适配器共同复用，避免重复实现进程管理与取消逻辑。

use std::env;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use serde_json::Value as JsonValue;

use crate::engine::agy;
use crate::engine::claude;
use crate::engine::codex;
use crate::engine::event::{AgentEvent, RunOptions, TurnResult, TurnStatus};
use crate::engine::launch::LaunchContext;
use crate::engine::pi;
use crate::engine::switcher::EngineKind;
use crate::infra::process::{CancelHandle, ManagedChild};

const MAX_STDERR_TAIL_BYTES: usize = 8192;

/// 准备交给公共流式执行器拉起的子进程命令与可选标准输入内容。
pub struct PreparedCommand {
    pub command: Command,
    /// `Some` 时通过独立线程写入子进程 stdin 并关闭以触发 EOF；`None` 时不操作 stdin。
    pub stdin_payload: Option<Vec<u8>>,
}

/// 子进程结束后回传给各家流式解析器的退出事实。
#[derive(Debug, Clone)]
pub struct ProcessOutcome {
    pub timed_out: bool,
    pub cancelled: bool,
    pub exit_code: Option<i32>,
    pub stderr_tail: String,
    pub writer_error: Option<String>,
}

/// 各家适配器在流结束收尾时返回的统一解析结果。
#[derive(Debug, Clone)]
pub struct ParsedTurn {
    pub status: TurnStatus,
    pub native_session_id: Option<String>,
    pub final_text: String,
    pub thinking_text: String,
    pub error_message: Option<String>,
}

/// 各家 CLI 流式输出解析器需实现的极简接口。
pub trait StreamParser {
    fn engine(&self) -> EngineKind;
    fn on_line(&mut self, line: &str, on_event: &mut dyn FnMut(&AgentEvent));
    fn finish(self, outcome: ProcessOutcome, fallback_native_id: Option<String>) -> ParsedTurn;
}

/// 根据目标引擎构造对应原生 CLI 命令，供轨迹日志记录与适配器共用。
pub fn build_engine_command(ctx: &LaunchContext, opts: &RunOptions) -> Command {
    match ctx.target.engine {
        EngineKind::Pi => pi::build_pi_command(ctx, opts),
        EngineKind::Codex => codex::build_codex_command(ctx, opts),
        EngineKind::Agy => agy::build_agy_command(ctx, opts),
        EngineKind::Claude => claude::build_claude_command(ctx, opts),
    }
}

/// 根据 [`LaunchContext`] 中的目标引擎派发并运行一轮原生 CLI 执行。
pub fn run_engine_turn(
    ctx: &LaunchContext,
    opts: &RunOptions,
    on_event: &mut dyn FnMut(&AgentEvent),
) -> Result<TurnResult, String> {
    run_engine_turn_with_hook(ctx, opts, |_| {}, on_event)
}

/// 根据目标引擎派发执行，并在子进程拉起后立即通过 `on_spawn` 暴露取消句柄。
pub fn run_engine_turn_with_hook<H>(
    ctx: &LaunchContext,
    opts: &RunOptions,
    on_spawn: H,
    on_event: &mut dyn FnMut(&AgentEvent),
) -> Result<TurnResult, String>
where
    H: FnOnce(CancelHandle),
{
    match ctx.target.engine {
        EngineKind::Pi => pi::run_pi_turn_with_hook(ctx, opts, on_spawn, on_event),
        EngineKind::Codex => codex::run_codex_turn_with_hook(ctx, opts, on_spawn, on_event),
        EngineKind::Agy => agy::run_agy_turn_with_hook(ctx, opts, on_spawn, on_event),
        EngineKind::Claude => claude::run_claude_turn_with_hook(ctx, opts, on_spawn, on_event),
    }
}

/// 执行已构造好的流式子进程命令，完成进程树保护、超时强杀与逐行事件派发。
pub fn run_streaming_command<P, H>(
    mut prepared: PreparedCommand,
    timeout: Option<Duration>,
    fallback_native_id: Option<String>,
    mut parser: P,
    on_spawn: H,
    on_event: &mut dyn FnMut(&AgentEvent),
) -> Result<TurnResult, String>
where
    P: StreamParser,
    H: FnOnce(CancelHandle),
{
    let engine = parser.engine();
    let engine_name = engine.as_str();

    let mut child = ManagedChild::spawn(&mut prepared.command)?;
    let cancel_handle = child.cancel_handle();
    on_spawn(cancel_handle.clone());

    let stdout = child
        .take_stdout()
        .ok_or_else(|| format!("missing piped stdout on {engine_name} child"))?;
    let stderr = child
        .take_stderr()
        .ok_or_else(|| format!("missing piped stderr on {engine_name} child"))?;

    // 若需要通过 stdin 传入完整提示词，则交给独立写入线程写完后主动 close，避免与 stdout 互锁。
    let writer_handle = match prepared.stdin_payload {
        Some(payload) => {
            let mut stdin = child
                .take_stdin()
                .ok_or_else(|| format!("missing piped stdin on {engine_name} child"))?;
            Some(std::thread::spawn(move || -> Result<(), String> {
                if !payload.is_empty() {
                    stdin
                        .write_all(&payload)
                        .map_err(|e| format!("failed writing prompt to {engine_name} stdin: {e}"))?;
                }
                stdin
                    .flush()
                    .map_err(|e| format!("failed flushing {engine_name} stdin: {e}"))?;
                Ok(())
            }))
        }
        None => None,
    };

    // 可选超时看门狗：到期仍未完成时直接终止整棵进程树。
    let timed_out = Arc::new(Mutex::new(false));
    let done_signal = Arc::new((Mutex::new(false), Condvar::new()));
    let watchdog = timeout.map(|dur| {
        let cancel_clone = cancel_handle.clone();
        let timed_out_clone = Arc::clone(&timed_out);
        let done_clone = Arc::clone(&done_signal);
        std::thread::spawn(move || {
            let (lock, cvar) = &*done_clone;
            let guard = lock.lock().unwrap();
            let (guard, wait_res) = cvar.wait_timeout_while(guard, dur, |done| !*done).unwrap();
            if !*guard && wait_res.timed_out() {
                if let Ok(mut flag) = timed_out_clone.lock() {
                    *flag = true;
                }
                cancel_clone.cancel();
            }
        })
    });

    // 持续抽干 stderr 并保留末尾片段，防止子进程因 stderr 缓冲区写满而死锁。
    let stderr_handle = std::thread::spawn(move || read_stderr_tail(stderr));

    // 按 `\n` 逐行读取 stdout 并实时交给对应引擎的 JSONL 解析器。
    let mut reader = BufReader::new(stdout);
    let mut line_buf = Vec::new();
    loop {
        line_buf.clear();
        let read_bytes = reader
            .read_until(b'\n', &mut line_buf)
            .map_err(|e| format!("failed reading {engine_name} stdout: {e}"))?;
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
        parser.on_line(&line, on_event);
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
    let writer_error = writer_handle
        .and_then(|h| h.join().ok())
        .and_then(Result::err);
    let stderr_tail = stderr_handle.join().unwrap_or_default();

    let exit_code = status.code();
    let was_timed_out = timed_out.lock().map(|g| *g).unwrap_or(false);
    let was_cancelled = cancel_handle.is_cancelled();

    let parsed = parser.finish(
        ProcessOutcome {
            timed_out: was_timed_out,
            cancelled: was_cancelled,
            exit_code,
            stderr_tail: stderr_tail.clone(),
            writer_error,
        },
        fallback_native_id,
    );

    on_event(&AgentEvent::TurnCompleted {
        status: parsed.status,
        final_text: parsed.final_text.clone(),
        native_session_id: parsed.native_session_id.clone(),
        error_message: parsed.error_message.clone(),
    });

    Ok(TurnResult {
        engine,
        status: parsed.status,
        native_session_id: parsed.native_session_id,
        final_text: parsed.final_text,
        thinking_text: parsed.thinking_text,
        error_message: parsed.error_message,
        exit_code,
        stderr_tail,
    })
}

/// 解析各家 CLI 可执行文件：优先使用显式路径，其次查 `PATH`（Windows 自动补全 `.exe/.cmd/.bat`），最后尝试固定安装目录。
pub fn resolve_cli_binary(hint: &Path, fallback_paths: &[PathBuf]) -> PathBuf {
    let raw = hint.to_string_lossy();
    if hint.is_absolute() || raw.contains('\\') || raw.contains('/') {
        return hint.to_path_buf();
    }
    if let Some(found) = find_in_path(hint) {
        return found;
    }
    for candidate in fallback_paths {
        if candidate.is_file() {
            return candidate.clone();
        }
    }
    hint.to_path_buf()
}

fn find_in_path(name: &Path) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let direct = dir.join(name);
        if direct.is_file() {
            return Some(direct);
        }
        #[cfg(windows)]
        if name.extension().is_none() {
            let base = name.to_string_lossy();
            for ext in ["exe", "cmd", "bat"] {
                let with_ext = dir.join(format!("{base}.{ext}"));
                if with_ext.is_file() {
                    return Some(with_ext);
                }
            }
        }
    }
    None
}

/// 按 Unicode 字符边界安全截断字符串，防止在中文等多字节字符中间切分造成 panic。
pub fn truncate_chars(raw: &str, max_chars: usize) -> String {
    let mut iter = raw.chars();
    let prefix: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

/// 生成供轨迹看板记录的脱敏裁剪参数摘要，避免长系统指令或长提示词撑爆 `trace.jsonl`。
pub fn summarize_command_args(cmd: &Command) -> Vec<String> {
    let mut prev_is_append_sys = false;
    cmd.get_args()
        .map(|arg| {
            let s = arg.to_string_lossy();
            let out = if prev_is_append_sys {
                truncate_chars(&s.replace('\n', "\\n"), 90)
            } else if let Some(rest) = s.strip_prefix("-p=") {
                format!("-p={}", truncate_chars(&rest.replace('\n', "\\n"), 90))
            } else if let Some(rest) = s.strip_prefix("developer_instructions=") {
                format!("developer_instructions={}", truncate_chars(rest, 90))
            } else {
                truncate_chars(&s, 120)
            };
            prev_is_append_sys = s == "--append-system-prompt";
            out
        })
        .collect()
}

/// 当流中没有显式错误文本时，从进程退出码与 `stderr` 尾部提取可读的失败提示。
pub fn derive_failure_message(
    engine: EngineKind,
    exit_code: Option<i32>,
    stderr_tail: &str,
) -> String {
    let trimmed = stderr_tail.trim();
    if !trimmed.is_empty() {
        return truncate_chars(trimmed, 500);
    }
    let name = engine.as_str();
    match exit_code {
        Some(code) => format!("{name} exited with status {code}"),
        None => format!("{name} terminated by signal"),
    }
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

pub(crate) fn json_str<'a>(val: &'a JsonValue, key: &str) -> Option<&'a str> {
    val.get(key).and_then(JsonValue::as_str)
}

pub(crate) fn json_bool(val: &JsonValue, key: &str) -> Option<bool> {
    val.get(key).and_then(JsonValue::as_bool)
}

pub(crate) fn json_u64(val: &JsonValue, key: &str) -> Option<u64> {
    val.get(key).and_then(JsonValue::as_u64)
}

pub(crate) fn json_str_or(val: &JsonValue, key: &str, fallback: &str) -> String {
    json_str(val, key).unwrap_or(fallback).to_string()
}

/// 将全量累积刷新文本转换为新增增量切片，避免在同一条目连续更新时重复打印。
pub(crate) fn emit_incremental_text(
    seen: &mut String,
    latest: &str,
    emit: &mut dyn FnMut(&str),
) {
    if latest.is_empty() {
        return;
    }
    if let Some(delta) = latest.strip_prefix(seen.as_str()) {
        if !delta.is_empty() {
            seen.push_str(delta);
            emit(delta);
        }
    } else if seen.as_str() != latest {
        *seen = latest.to_string();
        emit(latest);
    }
}
