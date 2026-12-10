//! 多 CLI / 多账号槽位轮换调度器：
//! 串联 `StaticSwitcher` 选路、同 Worktree 启动契约、原生资产投递、`transcript.jsonl` 增量记账、
//! 可关闭的 DSH 轨迹看板录制，以及失败自动切换备选槽位。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use crate::engine::event::{AgentEvent, RunOptions, TurnResult, TurnStatus};
use crate::engine::launch::{LaunchContext, prepare_launch};
use crate::projection::{self, ProjectedLaunch, ProjectionChannel, agy_bridge};
use crate::engine::runner::{build_engine_command, run_engine_turn_with_hook, summarize_command_args};
use crate::engine::switcher::{EngineKind, EngineSlot, EngineSwitcher, RouteRequest, StaticSwitcher};
use crate::infra::paths::{AperturePaths, now_epoch_secs};
use crate::infra::process::CancelHandle;
use crate::infra::trace::{
    TraceEventKind, TraceRecorder, clip_chars, resolve_trace_enabled, summarize_env_keys,
};
use crate::session::{Session, slot_binding_key, transcript};
use crate::workspace::SharedWorkspace;

static NEXT_TURN_SEQ: AtomicU64 = AtomicU64::new(1);

/// 控制多槽位轮换、原生会话投影与运行轨迹开关的行为选项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RotationOptions {
    /// 当首选槽位启动失败、返回错误或超时后依次尝试的备选槽位（支持 `codex:acct-2` 等精确槽位）。
    pub fallback_slots: Vec<EngineSlot>,
    /// 开启 `--engine auto` 时按 `config.toml` 全局顺序自动轮换备选槽位。
    pub auto_rotate: bool,
    /// 切换到与上一次不同的槽位时，是否自动从 `transcript.jsonl` 投影缺失轮次。
    pub auto_context: bool,
    /// `None` 时遵循 `config.toml` 与 `APERTURE_TRACE`；`Some(false)` 可单轮零开销关闭轨迹。
    pub trace_enabled: Option<bool>,
    /// 可选覆写 `agy-bridge` 安装状态判定（`None` 时自动检测本机插件目录，测试可无副作用注入）。
    pub agy_bridge_override: Option<bool>,
}

impl Default for RotationOptions {
    fn default() -> Self {
        Self {
            fallback_slots: Vec::new(),
            auto_rotate: false,
            auto_context: true,
            trace_enabled: None,
            agy_bridge_override: None,
        }
    }
}

/// 记录本轮调度中每一次槽位尝试的状态，便于终端摘要与排查。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptRecord {
    pub slot: EngineSlot,
    pub status: Option<TurnStatus>,
    pub error_message: Option<String>,
}

/// 一轮槽位调度完成后的完整返回值。
#[derive(Debug, Clone)]
pub struct RotationResult {
    pub selected: LaunchContext,
    pub result: TurnResult,
    pub attempts: Vec<AttemptRecord>,
    /// 本轮为新槽位补全或同步的前序对话轮数（同槽位续聊时恒为 0）。
    pub carried_turns: usize,
    /// 本轮实际采用的原生投影方式或安全降级渠道。
    pub projection_channel: ProjectionChannel,
    pub turn_id: String,
    pub trace_path: Option<PathBuf>,
}

/// 以默认无子进程取消钩子的方式运行一次成员轮次。
pub fn run_member_turn(
    paths: &AperturePaths,
    ws: &SharedWorkspace,
    session: &mut Session,
    member_name: &str,
    switcher: &StaticSwitcher,
    req: &RouteRequest,
    opts: &RunOptions,
    rotation: &RotationOptions,
    on_event: &mut dyn FnMut(&AgentEvent),
) -> Result<RotationResult, String> {
    run_member_turn_with_hook(
        paths,
        ws,
        session,
        member_name,
        switcher,
        req,
        opts,
        rotation,
        |_| {},
        on_event,
    )
}

/// 为指定成员执行一轮对话：同槽位原生零注入续聊，跨槽位走原生通道交接，失败时按备选链切换。
#[allow(clippy::too_many_arguments)]
pub fn run_member_turn_with_hook<H>(
    paths: &AperturePaths,
    ws: &SharedWorkspace,
    session: &mut Session,
    member_name: &str,
    switcher: &StaticSwitcher,
    req: &RouteRequest,
    opts: &RunOptions,
    rotation: &RotationOptions,
    mut on_spawn: H,
    on_event: &mut dyn FnMut(&AgentEvent),
) -> Result<RotationResult, String>
where
    H: FnMut(CancelHandle),
{
    let active_slot = {
        let member = session.member(member_name).ok_or_else(|| {
            format!(
                "member `{member_name}` not found in session `{}`",
                session.session_id
            )
        })?;
        member
            .active_engine
            .as_deref()
            .and_then(|eng| EngineKind::parse(eng).ok())
            .map(|engine| {
                EngineSlot::new(
                    engine,
                    member.active_profile.as_deref().unwrap_or("default"),
                )
            })
    };

    let preferred_slot = resolve_preferred_slot(switcher, req);
    let candidates = switcher.candidate_slots(
        preferred_slot.as_ref(),
        active_slot.as_ref(),
        &rotation.fallback_slots,
        rotation.auto_rotate,
    );
    if candidates.is_empty() {
        return Err("no candidate engine slots available for rotation".to_string());
    }

    let turn_id = next_turn_id();
    let trace_on = rotation
        .trace_enabled
        .unwrap_or_else(|| resolve_trace_enabled(switcher.trace_enabled(), false));
    let mut recorder = TraceRecorder::new(
        paths.session_trace_file(&session.session_id),
        &session.session_id,
        member_name,
        &turn_id,
        trace_on,
    );

    let mut attempts = Vec::new();
    let total = candidates.len();

    for (idx, slot) in candidates.iter().enumerate() {
        let is_first = idx == 0;
        let same_engine = slot.engine == candidates[0].engine;
        let next_slot = candidates.get(idx + 1);
        let slot_key = slot.key();

        // 切到另一家引擎时清空上一家专属 `--model`；同引擎切换备选号池则可继续复用模型覆写。
        let attempt_req = RouteRequest {
            preferred_engine: Some(slot.engine),
            preferred_profile: Some(slot.profile.clone()),
            model_override: if is_first || same_engine {
                req.model_override.clone()
            } else {
                None
            },
            member_name: member_name.to_string(),
        };

        let mut launch_ctx = match prepare_launch(paths, ws, session, member_name, switcher, &attempt_req) {
            Ok(c) => c,
            Err(err) => {
                attempts.push(AttemptRecord {
                    slot: slot.clone(),
                    status: None,
                    error_message: Some(err.clone()),
                });
                if let Some(next) = next_slot {
                    notify_fallback(
                        &mut recorder,
                        slot,
                        next,
                        &format!("unavailable ({err})"),
                        &err,
                        on_event,
                    );
                    continue;
                }
                return Err(err);
            }
        };

        let synced_seq = session
            .member(member_name)
            .map(|m| m.synced_seq_for(launch_ctx.target.engine.as_str(), &launch_ctx.target.profile_name))
            .unwrap_or(0);
        let agy_bridge_on = rotation
            .agy_bridge_override
            .unwrap_or_else(agy_bridge::is_bridge_installed);
        let projected = if rotation.auto_context {
            projection::project_for_slot(
                &launch_ctx,
                &paths.session_transcript_file(&session.session_id),
                member_name,
                slot,
                synced_seq,
                &turn_id,
                agy_bridge_on,
            )
        } else {
            ProjectedLaunch {
                system_context: opts.system_context.clone(),
                ..Default::default()
            }
        };

        let mut attempt_opts = opts.clone();
        if !is_first && !same_engine {
            attempt_opts.model_override = None;
        }
        apply_projection(&mut launch_ctx, &mut attempt_opts, &projected);

        record_prelaunch_trace(
            &mut recorder,
            &launch_ctx,
            &attempt_opts,
            &candidates,
            idx,
            &projected,
        );

        let started_at = Instant::now();
        let outcome = run_engine_turn_with_hook(
            &launch_ctx,
            &attempt_opts,
            |h| on_spawn(h),
            &mut |ev| {
                if recorder.is_enabled() {
                    record_runtime_event(&mut recorder, &slot_key, ev);
                }
                on_event(ev);
            },
        );
        let duration_ms = started_at.elapsed().as_millis() as u64;

        match outcome {
            Err(spawn_err) => {
                attempts.push(AttemptRecord {
                    slot: slot.clone(),
                    status: None,
                    error_message: Some(spawn_err.clone()),
                });
                recorder.record(
                    &slot_key,
                    TraceEventKind::TurnFinished {
                        status: TurnStatus::Failed,
                        duration_ms,
                        native_session_id: launch_ctx.native_session_id.clone(),
                        output_chars: 0,
                        thinking_chars: 0,
                        error_message: Some(spawn_err.clone()),
                    },
                );
                if let Some(next) = next_slot {
                    notify_fallback(
                        &mut recorder,
                        slot,
                        next,
                        &format!("failed to launch ({spawn_err})"),
                        &spawn_err,
                        on_event,
                    );
                    continue;
                }
                return Err(spawn_err);
            }
            Ok(turn_result) => {
                attempts.push(AttemptRecord {
                    slot: slot.clone(),
                    status: Some(turn_result.status),
                    error_message: turn_result.error_message.clone(),
                });
                recorder.record(
                    &slot_key,
                    TraceEventKind::TurnFinished {
                        status: turn_result.status,
                        duration_ms,
                        native_session_id: turn_result.native_session_id.clone(),
                        output_chars: turn_result.final_text.chars().count(),
                        thinking_chars: turn_result.thinking_text.chars().count(),
                        error_message: turn_result.error_message.clone(),
                    },
                );

                let binding_key = slot_binding_key(
                    launch_ctx.target.engine.as_str(),
                    &launch_ctx.target.profile_name,
                );
                if let Some(native_id) = turn_result.native_session_id.as_deref() {
                    session.bind_native_session(paths, member_name, &binding_key, native_id)?;
                }

                match turn_result.status {
                    TurnStatus::Completed => {
                        let tr_path = paths.session_transcript_file(&session.session_id);
                        let tr_rec = transcript::append_turn(
                            &tr_path,
                            member_name,
                            &binding_key,
                            &opts.prompt,
                            &turn_result.final_text,
                        )?;
                        session.record_slot_turn(
                            paths,
                            member_name,
                            launch_ctx.target.engine.as_str(),
                            &launch_ctx.target.profile_name,
                            turn_result.native_session_id.as_deref(),
                            Some(tr_rec.seq),
                        )?;
                    }
                    TurnStatus::Aborted => {
                        // 人工主动取消绝不触发备选槽位降级。
                    }
                    TurnStatus::Failed | TurnStatus::TimedOut => {
                        if let Some(next) = next_slot {
                            let reason = turn_result
                                .error_message
                                .as_deref()
                                .unwrap_or(turn_result.status.as_str());
                            notify_fallback(
                                &mut recorder,
                                slot,
                                next,
                                &format!("ended with {} ({reason})", turn_result.status.as_str()),
                                reason,
                                on_event,
                            );
                            continue;
                        }
                        if idx + 1 == total && active_slot.is_none() {
                            session.record_engine_run(
                                paths,
                                member_name,
                                launch_ctx.target.engine.as_str(),
                                &launch_ctx.target.profile_name,
                                turn_result.native_session_id.as_deref(),
                            )?;
                        }
                    }
                }
                return Ok(RotationResult {
                    selected: launch_ctx,
                    result: turn_result,
                    attempts,
                    carried_turns: projected.source_turns_count,
                    projection_channel: projected.channel,
                    turn_id,
                    trace_path: recorder.trace_path().map(Path::to_path_buf),
                });
            }
        }
    }

    Err("rotation loop exited unexpectedly without result".to_string())
}

fn notify_fallback(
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

fn resolve_preferred_slot(switcher: &StaticSwitcher, req: &RouteRequest) -> Option<EngineSlot> {
    match (req.preferred_engine, req.preferred_profile.as_deref()) {
        (Some(engine), Some(profile)) => Some(EngineSlot::new(engine, profile)),
        (Some(engine), None) => Some(EngineSlot::default_for(engine)),
        (None, Some(profile)) => switcher
            .profiles()
            .iter()
            .find(|p| p.name == profile)
            .map(|p| EngineSlot::new(p.engine, p.name.clone())),
        (None, None) => None,
    }
}

fn apply_projection(
    ctx: &mut LaunchContext,
    opts: &mut RunOptions,
    projected: &ProjectedLaunch,
) {
    if let Some(id) = &projected.override_native_session_id {
        ctx.native_session_id = Some(id.clone());
    }
    if let Some(pi_file) = &projected.override_pi_session_file {
        opts.pi_session_file = Some(pi_file.clone());
    }
    if let Some(sys_ctx) = &projected.system_context {
        opts.system_context = Some(sys_ctx.clone());
    }
    if let Some(hook_file) = &projected.agy_hook_payload_file {
        opts.agy_hook_file = Some(hook_file.clone());
    }
    if let Some(prefix) = &projected.agy_prompt_prefix {
        opts.agy_prompt_prefix = Some(prefix.clone());
    }
}

fn record_prelaunch_trace(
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

    let record_asset = |rec: &mut TraceRecorder, ch: &str, mech: &str, turns: usize, bytes: usize, prev: String| {
        rec.record(&slot_key, TraceEventKind::AssetInjected {
            channel: ch.to_string(), native_mechanism: mech.to_string(),
            source_turns: turns, bytes, preview: prev,
        });
    };

    let (ws_mech, skill_mech, sys_mech, prompt_mech) = match ctx.target.engine {
        EngineKind::Pi => ("pi:cwd", "pi:--skill", "pi:--append-system-prompt", "stdin"),
        EngineKind::Codex => ("codex:--cd/--add-dir", "codex:skill_ref", "codex:-c developer_instructions", "stdin (-)"),
        EngineKind::Agy => ("agy:cwd/--add-dir", "agy:skill_ref", "agy:explicit_context", "agy:-p="),
        EngineKind::Claude => ("claude:cwd/--add-dir", "claude:skill_ref", "claude:--append-system-prompt", "stdin"),
    };
    record_asset(
        recorder,
        "workspace",
        ws_mech,
        0,
        0,
        format!("{} (extra_dirs={})", ctx.work_dir.display(), ctx.extra_dirs.len()),
    );
    record_asset(recorder, "account_env", "process_env", 0, ctx.env.len(), summarize_env_keys(&ctx.env));
    if !opts.skill_paths.is_empty() {
        let joined = opts.skill_paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ");
        record_asset(recorder, "skill", skill_mech, 0, opts.skill_paths.len(), clip_chars(&joined, 200));
    }
    if let Some((ch, mech, turns, bytes, preview)) =
        projected.channel.trace_descriptor(&projected.preview_text, projected.payload_bytes)
    {
        record_asset(recorder, ch, &mech, turns, bytes, clip_chars(&preview, 200));
    } else if let Some(sys_ctx) = opts.system_context.as_deref().filter(|s| !s.is_empty()) {
        record_asset(recorder, "system_context", sys_mech, 0, sys_ctx.len(), clip_chars(sys_ctx, 200));
    }
    record_asset(recorder, "user_prompt", prompt_mech, 0, opts.prompt.len(), clip_chars(&opts.prompt, 200));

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

fn record_runtime_event(recorder: &mut TraceRecorder, slot_key: &str, ev: &AgentEvent) {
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

fn next_turn_id() -> String {
    let seq = NEXT_TURN_SEQ.fetch_add(1, Ordering::Relaxed);
    let secs = now_epoch_secs();
    let pid = std::process::id();
    format!("turn-{secs}-{pid:x}-{seq:02x}")
}
