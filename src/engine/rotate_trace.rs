//! 轮换调度轨迹录制辅助模块：
//! 负责将槽位选路、原生资产投递、进程拉起、实时工具活动、降级切换与回合收尾写入 `TraceRecorder`。

use crate::engine::event::{AgentEvent, RunOptions, TurnStatus};
use crate::engine::launch::LaunchContext;
use crate::engine::runner::{build_engine_command, summarize_command_args};
use crate::engine::switcher::{EngineKind, EngineSlot};
use crate::infra::trace::{TraceEventKind, TraceRecorder, clip_chars, summarize_env_keys};
use crate::projection::ProjectedLaunch;
use crate::session::slot_binding_key;

pub(crate) fn notify_fallback(
    recorder: &mut TraceRecorder,
    slot: &EngineSlot,
    next: &EngineSlot,
    detail: &str,
    reason: &str,
    on_event: &mut dyn FnMut(&AgentEvent),
) {
    let from_slot = slot.key();
    let to_slot = next.key();
    recorder.record(
        &from_slot,
        TraceEventKind::FallbackTriggered {
            from_slot: from_slot.clone(),
            to_slot: to_slot.clone(),
            reason: reason.to_string(),
        },
    );
    on_event(&AgentEvent::Warning {
        message: format!("slot `{from_slot}` {detail}; rotating to `{to_slot}`"),
    });
}

pub(crate) fn record_prelaunch_trace(
    recorder: &mut TraceRecorder,
    ctx: &LaunchContext,
    opts: &RunOptions,
    candidates: &[EngineSlot],
    attempt_idx: usize,
    projected: &ProjectedLaunch,
) {
    if !recorder.is_enabled() {
        return;
    }
    let slot_key = slot_binding_key(ctx.target.engine.as_str(), &ctx.target.profile_name);
    recorder.record(
        &slot_key,
        TraceEventKind::RouteSelected {
            candidates: candidates.iter().map(EngineSlot::key).collect(),
            reason: if attempt_idx == 0 {
                "initial".to_string()
            } else {
                "fallback".to_string()
            },
            work_dir: ctx.work_dir.display().to_string(),
            extra_dirs: ctx
                .extra_dirs
                .iter()
                .map(|p| p.display().to_string())
                .collect(),
            resume_native_id: ctx.native_session_id.clone(),
        },
    );

    let record_asset = |rec: &mut TraceRecorder,
                        ch: &str,
                        mech: &str,
                        turns: usize,
                        bytes: usize,
                        prev: String| {
        rec.record(
            &slot_key,
            TraceEventKind::AssetInjected {
                channel: ch.to_string(),
                native_mechanism: mech.to_string(),
                source_turns: turns,
                bytes,
                preview: prev,
            },
        );
    };

    let (ws_mech, skill_mech, sys_mech, prompt_mech) = match ctx.target.engine {
        EngineKind::Pi => ("pi:cwd", "pi:--skill", "pi:--append-system-prompt", "stdin"),
        EngineKind::Codex => (
            "codex:--cd/--add-dir",
            "codex:skill_ref",
            "codex:-c developer_instructions",
            "stdin (-)",
        ),
        EngineKind::Agy => (
            "agy:cwd/--add-dir",
            "agy:skill_ref",
            "agy:explicit_context",
            "agy:-p=",
        ),
        EngineKind::Claude => (
            "claude:cwd/--add-dir",
            "claude:skill_ref",
            "claude:--append-system-prompt",
            "stdin",
        ),
    };
    record_asset(
        recorder,
        "workspace",
        ws_mech,
        0,
        0,
        format!(
            "{} (extra_dirs={})",
            ctx.work_dir.display(),
            ctx.extra_dirs.len()
        ),
    );
    record_asset(
        recorder,
        "account_env",
        "process_env",
        0,
        ctx.env.len(),
        summarize_env_keys(&ctx.env),
    );
    if !opts.skill_paths.is_empty() {
        let joined = opts
            .skill_paths
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        record_asset(
            recorder,
            "skill",
            skill_mech,
            0,
            opts.skill_paths.len(),
            clip_chars(&joined, 200),
        );
    }
    if let Some((ch, mech, turns, bytes, preview)) = projected
        .channel
        .trace_descriptor(&projected.preview_text, projected.payload_bytes)
    {
        record_asset(recorder, ch, &mech, turns, bytes, clip_chars(&preview, 200));
    } else if let Some(sys_ctx) = opts.system_context.as_deref().filter(|s| !s.is_empty()) {
        record_asset(
            recorder,
            "system_context",
            sys_mech,
            0,
            sys_ctx.len(),
            clip_chars(sys_ctx, 200),
        );
    }
    record_asset(
        recorder,
        "user_prompt",
        prompt_mech,
        0,
        opts.prompt.len(),
        clip_chars(&opts.prompt, 200),
    );

    let cmd = build_engine_command(ctx, opts);
    recorder.record(
        &slot_key,
        TraceEventKind::ProcessSpawned {
            binary: cmd.get_program().to_string_lossy().into_owned(),
            args_preview: summarize_command_args(&cmd),
            cwd: ctx.work_dir.display().to_string(),
        },
    );
}

pub(crate) fn record_runtime_event(recorder: &mut TraceRecorder, slot_key: &str, ev: &AgentEvent) {
    match ev {
        AgentEvent::SessionReady {
            native_session_id, ..
        } => {
            recorder.record(
                slot_key,
                TraceEventKind::SessionBound {
                    native_session_id: native_session_id.clone(),
                },
            );
        }
        AgentEvent::ToolStart {
            call_id,
            tool_name,
            args_summary,
        } => {
            recorder.record(
                slot_key,
                TraceEventKind::ToolActivity {
                    phase: "start".to_string(),
                    call_id: call_id.clone(),
                    tool_name: tool_name.clone(),
                    summary: clip_chars(args_summary, 200),
                    is_error: None,
                    duration_ms: None,
                },
            );
        }
        AgentEvent::ToolEnd {
            call_id,
            tool_name,
            is_error,
            duration_ms,
            output_preview,
        } => {
            recorder.record(
                slot_key,
                TraceEventKind::ToolActivity {
                    phase: "end".to_string(),
                    call_id: call_id.clone(),
                    tool_name: tool_name.clone(),
                    summary: clip_chars(output_preview, 200),
                    is_error: Some(*is_error),
                    duration_ms: *duration_ms,
                },
            );
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn record_turn_finished(
    recorder: &mut TraceRecorder,
    slot_key: &str,
    status: TurnStatus,
    duration_ms: u64,
    native_session_id: Option<String>,
    output_chars: usize,
    thinking_chars: usize,
    error_message: Option<String>,
) {
    recorder.record(
        slot_key,
        TraceEventKind::TurnFinished {
            status,
            duration_ms,
            native_session_id,
            output_chars,
            thinking_chars,
            error_message,
        },
    );
}
