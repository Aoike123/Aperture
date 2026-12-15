//! 多 CLI / 多账号槽位轮换调度器：
//! 串联 `StaticSwitcher` 与 `EconomyLedger` 选路、同 Worktree 启动契约、原生资产投递、
//! `transcript.jsonl` 增量记账、可关闭的全链路运行轨迹录制，以及带脏写保护的失败自动切换。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use crate::economy::{
    EconomyLedger, UsageEntry, capture_worktree_fingerprint, has_dirty_mutation,
};
use crate::engine::event::{AgentEvent, RunOptions, TurnResult, TurnStatus};
use crate::engine::launch::{LaunchContext, prepare_launch};
use crate::engine::rotate_trace::{
    notify_fallback, record_prelaunch_trace, record_runtime_event, record_turn_finished,
};
use crate::engine::runner::run_engine_turn_with_hook;
use crate::engine::switcher::{EngineKind, EngineSlot, EngineSwitcher, RouteRequest, StaticSwitcher};
use crate::infra::paths::{AperturePaths, now_epoch_secs};
use crate::infra::process::CancelHandle;
use crate::infra::trace::{TraceRecorder, resolve_trace_enabled};
use crate::projection::{self, ProjectedLaunch, ProjectionChannel, agy_bridge};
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

/// 为指定成员执行一轮对话：同槽位原生零注入续聊，跨槽位走原生通道交接，失败时按算力账本与脏写护栏安全切换。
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
    let raw_candidates = switcher.candidate_slots(
        preferred_slot.as_ref(),
        active_slot.as_ref(),
        &rotation.fallback_slots,
        rotation.auto_rotate,
    );
    if raw_candidates.is_empty() {
        return Err("no candidate engine slots available for rotation".to_string());
    }

    let mut ledger = EconomyLedger::load(paths)?;
    let candidates = if rotation.auto_rotate || !rotation.fallback_slots.is_empty() {
        ledger.filter_available_slots(&raw_candidates, now_epoch_secs())
    } else {
        raw_candidates
    };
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
    let prompt_chars = opts.prompt.chars().count();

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

        let mut launch_ctx =
            match prepare_launch(paths, ws, session, member_name, switcher, &attempt_req) {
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
            .map(|m| {
                m.synced_seq_for(
                    launch_ctx.target.engine.as_str(),
                    &launch_ctx.target.profile_name,
                )
            })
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

        let pre_fp = capture_worktree_fingerprint(&launch_ctx.work_dir);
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
                record_turn_finished(
                    &mut recorder,
                    &slot_key,
                    TurnStatus::Failed,
                    duration_ms,
                    launch_ctx.native_session_id.clone(),
                    0,
                    0,
                    Some(spawn_err.clone()),
                );
                let _ = ledger.record_turn_outcome(
                    paths,
                    &UsageEntry {
                        timestamp_epoch_secs: now_epoch_secs(),
                        session_id: session.session_id.clone(),
                        member: member_name.to_string(),
                        turn_id: turn_id.clone(),
                        slot: slot_key.clone(),
                        status: TurnStatus::Failed,
                        duration_ms,
                        prompt_chars,
                        output_chars: 0,
                        thinking_chars: 0,
                    },
                    Some(&spawn_err),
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
                let output_chars = turn_result.final_text.chars().count();
                let thinking_chars = turn_result.thinking_text.chars().count();
                record_turn_finished(
                    &mut recorder,
                    &slot_key,
                    turn_result.status,
                    duration_ms,
                    turn_result.native_session_id.clone(),
                    output_chars,
                    thinking_chars,
                    turn_result.error_message.clone(),
                );
                let _ = ledger.record_turn_outcome(
                    paths,
                    &UsageEntry {
                        timestamp_epoch_secs: now_epoch_secs(),
                        session_id: session.session_id.clone(),
                        member: member_name.to_string(),
                        turn_id: turn_id.clone(),
                        slot: slot_key.clone(),
                        status: turn_result.status,
                        duration_ms,
                        prompt_chars,
                        output_chars,
                        thinking_chars,
                    },
                    turn_result.error_message.as_deref(),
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
                            if has_dirty_mutation(pre_fp.as_ref(), &launch_ctx.work_dir) {
                                on_event(&AgentEvent::Warning {
                                    message: format!(
                                        "slot `{slot_key}` failed after mutating files in `{}`; halting auto-rotation to `{}` to prevent dirty replay",
                                        launch_ctx.work_dir.display(),
                                        next.key()
                                    ),
                                });
                            } else {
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
                        }
                        if active_slot.is_none() {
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

fn apply_projection(ctx: &mut LaunchContext, opts: &mut RunOptions, projected: &ProjectedLaunch) {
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

fn next_turn_id() -> String {
    let seq = NEXT_TURN_SEQ.fetch_add(1, Ordering::Relaxed);
    let secs = now_epoch_secs();
    let pid = std::process::id();
    format!("turn-{secs}-{pid:x}-{seq:02x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    use crate::engine::switcher::EngineProfile;
    use crate::infra::paths::normalize_path;
    use crate::infra::process::headless_command;
    use crate::session::WorkspaceMode;
    use crate::workspace::worktree::AllocateOptions;

    #[test]
    fn skips_cooled_down_slots_and_blocks_fallback_replay_after_dirty_mutation() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = normalize_path(&std::env::temp_dir().join(format!("aperture-rot-econ-{nanos}")));
        let (repo, home, bin_dir) = (root.join("repo"), root.join("home"), root.join("bin"));
        for d in [&repo, &home, &bin_dir] {
            fs::create_dir_all(d).unwrap();
        }
        for args in [&["init"][..], &["config", "user.name", "A"], &["config", "user.email", "a@b.c"]] {
            assert!(headless_command("git").arg("-C").arg(&repo).args(args).output().unwrap().status.success());
        }
        fs::write(repo.join("README.md"), "# Init\n").unwrap();
        assert!(headless_command("git").arg("-C").arg(&repo).args(["add", "."]).output().unwrap().status.success());
        assert!(headless_command("git").arg("-C").arg(&repo).args(["commit", "-m", "init"]).output().unwrap().status.success());

        let (helper_src, helper_bin) = (bin_dir.join("s.rs"), bin_dir.join(format!("s{}", std::env::consts::EXE_SUFFIX)));
        fs::write(&helper_src, r##"use std::{env, fs, io::Read};
fn main() {
    let mut b = String::new(); let _ = std::io::stdin().read_to_string(&mut b);
    if env::var("STUB_ACTION").unwrap_or_default() == "dirty_fail" {
        fs::write("dirty.txt", "partial").unwrap();
        println!(r#"{{"type":"turn.failed","error":{{"message":"crashed after write"}}}}"#);
        std::process::exit(1);
    }
    println!(r#"{{"type":"thread.started","thread_id":"thr-ok"}}"#);
    println!(r#"{{"type":"item.completed","item":{{"id":"m1","type":"agent_message","text":"ok"}}}}"#);
    println!(r#"{{"type":"turn.completed"}}"#);
}"##).unwrap();
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        assert!(headless_command(rustc).arg(&helper_src).arg("-o").arg(&helper_bin).status().unwrap().success());

        let dirty_env = BTreeMap::from([("STUB_ACTION".into(), "dirty_fail".into())]);
        let switcher = StaticSwitcher::new(vec![
            EngineProfile { name: "acct-1".into(), engine: EngineKind::Codex, binary: Some(helper_bin.clone()), model: None, isolated_home: true, extra_env: dirty_env },
            EngineProfile { name: "acct-2".into(), engine: EngineKind::Codex, binary: Some(helper_bin), model: None, isolated_home: true, extra_env: BTreeMap::new() },
        ]);

        let paths = AperturePaths::from_root(home);
        let ws = SharedWorkspace::discover_or_load(&paths, &repo).unwrap();
        let mut session = Session::create(&paths, &ws, Some("s-guard".into())).unwrap();
        session.add_member(&paths, &ws, "main", WorkspaceMode::Inherit, AllocateOptions::default()).unwrap();

        let req = RouteRequest { preferred_engine: Some(EngineKind::Codex), preferred_profile: Some("acct-1".into()), ..Default::default() };
        let rot_opts = RotationOptions { fallback_slots: vec![EngineSlot::new(EngineKind::Codex, "acct-2")], trace_enabled: Some(false), ..Default::default() };

        // 1. 脏写失败：阻止自动重放到 acct-2，并发出明确告警。
        let mut warnings = Vec::new();
        let dirty_rot = run_member_turn(&paths, &ws, &mut session, "main", &switcher, &req, &RunOptions { prompt: "try".into(), ..Default::default() }, &rot_opts, &mut |ev| {
            if let AgentEvent::Warning { message } = ev { warnings.push(message.clone()); }
        }).unwrap();
        assert_eq!(dirty_rot.result.status, TurnStatus::Failed);
        assert_eq!(dirty_rot.attempts.len(), 1);
        assert!(warnings.iter().any(|w| w.contains("dirty replay")));

        // 2. 下一轮：acct-1 因前次失败已进入 EconomyLedger 冷却，选路直接跳过 acct-1 命中健康 acct-2。
        let clean_rot = run_member_turn(&paths, &ws, &mut session, "main", &switcher, &req, &RunOptions { prompt: "ok".into(), ..Default::default() }, &rot_opts, &mut |_| {}).unwrap();
        assert_eq!(clean_rot.result.status, TurnStatus::Completed);
        assert_eq!(clean_rot.attempts.len(), 1);
        assert_eq!(clean_rot.selected.target.profile_name, "acct-2");
        let _ = fs::remove_dir_all(&root);
    }
}
