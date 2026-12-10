//! DSH 风格全链路运行轨迹看板（`sessions/<id>/trace.jsonl`）：
//! 精确记录每一次调度中「给哪个槽位注入了什么身份的资产」以及「过程中真的读写/执行了什么」，
//! 支持通过 `config.toml`、`APERTURE_TRACE=0` 或 `--no-trace` 一键零开销关闭。

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::engine::event::TurnStatus;

/// `config.toml` 中 `[trace]` 分段的配置结构（默认开启）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceConfig {
    #[serde(default = "default_trace_enabled")]
    pub enabled: bool,
}

impl Default for TraceConfig {
    fn default() -> Self {
        Self {
            enabled: default_trace_enabled(),
        }
    }
}

fn default_trace_enabled() -> bool {
    true
}

/// 解析最终轨迹开关优先级：CLI `--no-trace` > `APERTURE_TRACE` 环境变量 > `config.toml`。
pub fn resolve_trace_enabled(config_enabled: bool, cli_disable: bool) -> bool {
    if cli_disable {
        return false;
    }
    if let Ok(raw) = std::env::var("APERTURE_TRACE") {
        match raw.trim().to_ascii_lowercase().as_str() {
            "0" | "false" | "off" | "no" => return false,
            "1" | "true" | "on" | "yes" => return true,
            _ => {}
        }
    }
    config_enabled
}

/// 单条轨迹看板事件（追加写入 JSONL）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceEvent {
    pub seq: u64,
    pub timestamp_ms: u128,
    pub turn_id: String,
    pub session_id: String,
    pub member: String,
    pub slot: String,
    pub kind: TraceEventKind,
}

/// 覆盖选路、资产注入、进程拉起、真实工具动作与失败切换的轨迹事件明细。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum TraceEventKind {
    /// 切换者完成候选槽位排布并选定本轮起步场地与原生续聊句柄。
    RouteSelected {
        candidates: Vec<String>,
        reason: String,
        work_dir: String,
        extra_dirs: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resume_native_id: Option<String>,
    },
    /// 按清晰身份与各家真实底层通道投递资产（工作区、隔离环境、Skill、系统背景、纯净用户输入）。
    AssetInjected {
        channel: String,
        native_mechanism: String,
        source_turns: usize,
        bytes: usize,
        preview: String,
    },
    /// 子进程实际拉起时的执行程序与裁剪后参数快照。
    ProcessSpawned {
        binary: String,
        args_preview: Vec<String>,
        cwd: String,
    },
    /// 底层 CLI 返回并持久化其原生会话 ID。
    SessionBound { native_session_id: String },
    /// 模型在执行中真实触发的外部工具或命令活动。
    ToolActivity {
        phase: String,
        call_id: String,
        tool_name: String,
        summary: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
    },
    /// 当前槽位失败或超时后自动切换到备选槽位。
    FallbackTriggered {
        from_slot: String,
        to_slot: String,
        reason: String,
    },
    /// 本轮执结并汇总耗时与产物统计。
    TurnFinished {
        status: TurnStatus,
        duration_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        native_session_id: Option<String>,
        output_chars: usize,
        thinking_chars: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_message: Option<String>,
    },
}

/// 零开销轨迹录制器：关闭时直接短路返回，绝不产生任何序列化与磁盘 IO。
#[derive(Debug, Clone)]
pub struct TraceRecorder {
    enabled: bool,
    path: PathBuf,
    session_id: String,
    member: String,
    turn_id: String,
    next_seq: u64,
    seq_initialized: bool,
}

impl TraceRecorder {
    pub fn new(
        trace_path: PathBuf,
        session_id: impl Into<String>,
        member: impl Into<String>,
        turn_id: impl Into<String>,
        enabled: bool,
    ) -> Self {
        Self {
            enabled,
            path: trace_path,
            session_id: session_id.into(),
            member: member.into(),
            turn_id: turn_id.into(),
            next_seq: 1,
            seq_initialized: false,
        }
    }

    pub fn disabled() -> Self {
        Self::new(PathBuf::new(), "", "", "", false)
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn trace_path(&self) -> Option<&Path> {
        if self.enabled {
            Some(&self.path)
        } else {
            None
        }
    }

    /// 追加一条轨迹事件；关闭或偶发写盘异常时静默跳过，绝不干扰主任务运行。
    pub fn record(&mut self, slot: &str, kind: TraceEventKind) {
        if !self.enabled {
            return;
        }
        if !self.seq_initialized {
            if let Some(parent) = self.path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let last_seq = read_trace_events(&self.path)
                .ok()
                .and_then(|v| v.last().map(|e| e.seq))
                .unwrap_or(0);
            self.next_seq = last_seq + 1;
            self.seq_initialized = true;
        }

        let event = TraceEvent {
            seq: self.next_seq,
            timestamp_ms: now_epoch_millis(),
            turn_id: self.turn_id.clone(),
            session_id: self.session_id.clone(),
            member: self.member.clone(),
            slot: slot.to_string(),
            kind,
        };
        let Ok(line) = serde_json::to_string(&event) else {
            return;
        };
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&self.path) {
            if writeln!(file, "{line}").is_ok() {
                self.next_seq += 1;
            }
        }
    }
}

/// 读取会话全部轨迹记录；文件不存在时返回空列表。
pub fn read_trace_events(path: &Path) -> Result<Vec<TraceEvent>, String> {
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("failed to read trace {}: {e}", path.display()))?;
    let mut events = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let item: TraceEvent = serde_json::from_str(trimmed).map_err(|e| {
            format!(
                "invalid trace JSONL at {} line {}: {e}",
                path.display(),
                idx + 1
            )
        })?;
        events.push(item);
    }
    Ok(events)
}

/// 汇总注入的环境变量键值并自动脱敏敏感凭据，确保轨迹日志不泄漏 API Key / Token。
pub fn summarize_env_keys(env: &BTreeMap<String, String>) -> String {
    if env.is_empty() {
        return "<none>".to_string();
    }
    env.iter()
        .map(|(k, v)| {
            let upper = k.to_ascii_uppercase();
            let sensitive = ["KEY", "TOKEN", "SECRET", "PASS", "AUTH", "CREDENTIAL"]
                .iter()
                .any(|kw| upper.contains(kw));
            if sensitive {
                format!("{k}=<redacted>")
            } else {
                format!("{k}={}", clip_chars(v, 80))
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// 将轨迹事件格式化为按轮次分组、带相对毫秒偏移的 DSH 风格可读看板。
pub fn format_trace_board(
    events: &[TraceEvent],
    turn_filter: Option<&str>,
    limit: Option<usize>,
) -> String {
    let mut filtered: Vec<&TraceEvent> = events
        .iter()
        .filter(|e| turn_filter.is_none_or(|t| e.turn_id == t))
        .collect();
    if let Some(n) = limit {
        if filtered.len() > n {
            filtered = filtered.split_off(filtered.len() - n);
        }
    }
    if filtered.is_empty() {
        return "no trace events matched".to_string();
    }

    let mut lines = Vec::new();
    let mut current_turn = String::new();
    let mut turn_start_ms = 0u128;

    for ev in filtered {
        if ev.turn_id != current_turn {
            current_turn = ev.turn_id.clone();
            turn_start_ms = ev.timestamp_ms;
            if !lines.is_empty() {
                lines.push(String::new());
            }
            lines.push(format!(
                "=== Turn {} (session={} member={}) ===",
                ev.turn_id, ev.session_id, ev.member
            ));
        }
        let delta_ms = ev.timestamp_ms.saturating_sub(turn_start_ms);
        let slot_tag = format!("[{}]", ev.slot);
        lines.push(format!(
            "  [+{delta_ms:04}ms] #{:<3} {slot_tag:<16} {}",
            ev.seq,
            format_event_kind(&ev.kind)
        ));
    }
    lines.join("\n")
}

fn format_event_kind(kind: &TraceEventKind) -> String {
    match kind {
        TraceEventKind::RouteSelected {
            candidates,
            reason,
            work_dir,
            extra_dirs,
            resume_native_id,
        } => {
            let resume = resume_native_id.as_deref().unwrap_or("<new>");
            format!(
                "route   reason={reason} candidates=[{}] cwd={work_dir} extra={} resume={resume}",
                candidates.join(" -> "),
                extra_dirs.len()
            )
        }
        TraceEventKind::AssetInjected {
            channel,
            native_mechanism,
            source_turns,
            bytes,
            preview,
        } => {
            let turns = if *source_turns > 0 {
                format!(" turns={source_turns}")
            } else {
                String::new()
            };
            format!(
                "inject  {channel:<14} via {native_mechanism}{turns} ({bytes}B): {}",
                preview.replace('\n', "\\n")
            )
        }
        TraceEventKind::ProcessSpawned {
            binary,
            args_preview,
            cwd,
        } => format!(
            "spawn   {binary} [{}] cwd={cwd}",
            args_preview.join(" ")
        ),
        TraceEventKind::SessionBound { native_session_id } => {
            format!("session bound native_id={native_session_id}")
        }
        TraceEventKind::ToolActivity {
            phase,
            call_id,
            tool_name,
            summary,
            is_error,
            duration_ms,
        } => {
            let err = is_error.map(|b| format!(" error={b}")).unwrap_or_default();
            let ms = duration_ms.map(|d| format!(" ({d}ms)")).unwrap_or_default();
            format!(
                "tool:{phase:<5} {tool_name} ({call_id}){err}{ms} {}",
                summary.replace('\n', " ")
            )
        }
        TraceEventKind::FallbackTriggered {
            from_slot,
            to_slot,
            reason,
        } => format!("rotate  {from_slot} -> {to_slot} reason={reason}"),
        TraceEventKind::TurnFinished {
            status,
            duration_ms,
            native_session_id,
            output_chars,
            thinking_chars,
            error_message,
        } => {
            let err = error_message
                .as_deref()
                .map(|m| format!(" err={m}"))
                .unwrap_or_default();
            format!(
                "finish  status={} duration={duration_ms}ms out={output_chars}ch think={thinking_chars}ch native_id={}{err}",
                status.as_str(),
                native_session_id.as_deref().unwrap_or("-")
            )
        }
    }
}

/// 按字符边界截断轨迹预览字符串（防止大文本或密钥长串撑爆日志）。
pub fn clip_chars(raw: &str, max_chars: usize) -> String {
    let mut iter = raw.chars();
    let prefix: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

fn now_epoch_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_recorder_touches_no_disk_and_enabled_redacts_secrets() {
        let nanos = now_epoch_millis();
        let dir = std::env::temp_dir().join(format!("aperture-trace-unit-{nanos}"));
        let disabled_path = dir.join("disabled.jsonl");

        let mut off = TraceRecorder::new(disabled_path.clone(), "s1", "main", "t1", false);
        off.record(
            "pi:default",
            TraceEventKind::AssetInjected {
                channel: "user_prompt".into(),
                native_mechanism: "stdin".into(),
                source_turns: 0,
                bytes: 2,
                preview: "hi".into(),
            },
        );
        assert!(!disabled_path.exists());

        let mut env = BTreeMap::new();
        env.insert("OPENAI_API_KEY".into(), "sk-secret-value".into());
        env.insert("APERTURE_SESSION_ID".into(), "s1".into());
        let env_summary = summarize_env_keys(&env);
        assert!(env_summary.contains("OPENAI_API_KEY=<redacted>"));
        assert!(!env_summary.contains("sk-secret-value"));
        assert!(env_summary.contains("APERTURE_SESSION_ID=s1"));

        let active_path = dir.join("trace.jsonl");
        let mut on = TraceRecorder::new(active_path.clone(), "s1", "main", "turn-1", true);
        on.record(
            "codex:acct-1",
            TraceEventKind::AssetInjected {
                channel: "system_context".into(),
                native_mechanism: "codex:-c developer_instructions".into(),
                source_turns: 2,
                bytes: 120,
                preview: "前序两轮背景".into(),
            },
        );
        on.record(
            "codex:acct-1",
            TraceEventKind::ToolActivity {
                phase: "end".into(),
                call_id: "c1".into(),
                tool_name: "command_execution".into(),
                summary: "cargo check".into(),
                is_error: Some(false),
                duration_ms: Some(42),
            },
        );

        let events = read_trace_events(&active_path).unwrap();
        assert_eq!(events.len(), 2);
        let board = format_trace_board(&events, None, None);
        assert!(board.contains("=== Turn turn-1"));
        assert!(board.contains("codex:-c developer_instructions"));
        assert!(board.contains("command_execution"));

        let _ = fs::remove_dir_all(&dir);
    }
}
