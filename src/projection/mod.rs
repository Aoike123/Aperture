//! 跨槽位原生会话投影层：
//! 参考 `casr` 与 `session-migrate` 的「中立 IR → 原子写入原生格式 → 回读校验 → 失败自动降级」架构，
//! 为 `pi`、`codex`、`claude` 生成真正的多轮 JSONL 会话，并为 `agy` 提供官方 `PreInvocation` 钩子摘要通道。

pub mod agy_bridge;
pub mod checkpoint;
pub mod jsonl;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::engine::launch::LaunchContext;
use crate::engine::switcher::{EngineKind, EngineSlot};
use crate::infra::paths::{default_claude_config_dir, default_codex_home_dir};
use crate::session::transcript::{self, TranscriptTurn};

static NEXT_ID_SEQ: AtomicU64 = AtomicU64::new(1);

/// 本轮跨槽位交接实际采用的原生投影方式或安全降级路径。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ProjectionChannel {
    /// 无需跨槽位背景补充（首轮起步或同槽位原生续聊）。
    #[default]
    None,
    /// 写入或增量追加进 Pi 官方 v3 JSONL 会话文件，由 `--session <file>` 拉起真多轮。
    PiNativeSession {
        session_file: PathBuf,
        session_id: String,
        turns_written: usize,
        appended: bool,
    },
    /// 合成独立 Codex `rollout-*.jsonl`（零 SQLite 侵入），由 `exec resume <id>` 拉起真多轮。
    CodexNativeRollout {
        rollout_file: PathBuf,
        thread_id: String,
        turns_written: usize,
    },
    /// 合成 Claude Code 项目级 `projects/<cwd>/<id>.jsonl`（零 SQLite 侵入），由 `--resume <id>` 拉起真多轮。
    ClaudeNativeSession {
        session_file: PathBuf,
        session_id: String,
        turns_written: usize,
    },
    /// 通过 `agy` 官方 `PreInvocation` 钩子在时间线一次性注入结构化压缩检查点摘要。
    AgyPreInvocationHook {
        payload_file: PathBuf,
        turns_summarized: usize,
    },
    /// 尚未安装 `agy-bridge` 插件时的透明降级：仅在接棒首轮安全前置检查点摘要（绝不伪造 `AGENTS.md`）。
    AgyPromptFallback {
        turns_summarized: usize,
        reason: String,
    },
    /// 原生 JSONL 写入或回读校验失败时，自动降级为目标引擎官方系统指令通道。
    SystemContextFallback {
        mechanism: String,
        turns_summarized: usize,
        reason: String,
    },
}

impl ProjectionChannel {
    /// 返回简短可读标签，供终端运行收尾与排查展示。
    pub fn short_label(&self) -> String {
        match self {
            Self::None => "none".to_string(),
            Self::PiNativeSession { appended: true, .. } => "pi:v3_jsonl(append)".to_string(),
            Self::PiNativeSession { appended: false, .. } => "pi:v3_jsonl".to_string(),
            Self::CodexNativeRollout { .. } => "codex:rollout_jsonl".to_string(),
            Self::ClaudeNativeSession { .. } => "claude:project_jsonl".to_string(),
            Self::AgyPreInvocationHook { .. } => "agy:PreInvocation_hook".to_string(),
            Self::AgyPromptFallback { .. } => "agy:prompt_fallback".to_string(),
            Self::SystemContextFallback { mechanism, .. } => format!("fallback:{mechanism}"),
        }
    }

    /// 转换为 DSH 轨迹看板 `AssetInjected` 所需的标准描述元组 `(channel, native_mechanism, source_turns, bytes, preview)`。
    pub fn trace_descriptor(
        &self,
        preview_text: &str,
        bytes: usize,
    ) -> Option<(&'static str, String, usize, usize, String)> {
        match self {
            Self::None => Option::None,
            Self::PiNativeSession {
                turns_written,
                appended,
                ..
            } => {
                let mech = if *appended {
                    "pi:--session(v3_jsonl_append)"
                } else {
                    "pi:--session(v3_jsonl)"
                };
                Some((
                    "native_session",
                    mech.to_string(),
                    *turns_written,
                    bytes,
                    preview_text.to_string(),
                ))
            }
            Self::CodexNativeRollout { turns_written, .. } => Some((
                "native_session",
                "codex:resume(rollout_jsonl)".to_string(),
                *turns_written,
                bytes,
                preview_text.to_string(),
            )),
            Self::ClaudeNativeSession { turns_written, .. } => Some((
                "native_session",
                "claude:--resume(project_jsonl)".to_string(),
                *turns_written,
                bytes,
                preview_text.to_string(),
            )),
            Self::AgyPreInvocationHook {
                turns_summarized, ..
            } => Some((
                "checkpoint_hook",
                "agy:PreInvocation(systemMessage)".to_string(),
                *turns_summarized,
                bytes,
                preview_text.to_string(),
            )),
            Self::AgyPromptFallback {
                turns_summarized,
                reason,
            } => Some((
                "checkpoint_fallback",
                format!("agy:prompt_prefix({reason})"),
                *turns_summarized,
                bytes,
                preview_text.to_string(),
            )),
            Self::SystemContextFallback {
                mechanism,
                turns_summarized,
                reason,
            } => Some((
                "system_context",
                format!("{mechanism}[fallback:{reason}]"),
                *turns_summarized,
                bytes,
                preview_text.to_string(),
            )),
        }
    }
}

/// 单轮跨槽位投影后附加到 `LaunchContext` 与 `RunOptions` 的启动补丁。
#[derive(Debug, Clone, Default)]
pub struct ProjectedLaunch {
    pub channel: ProjectionChannel,
    pub override_native_session_id: Option<String>,
    pub override_pi_session_file: Option<PathBuf>,
    pub system_context: Option<String>,
    pub agy_hook_payload_file: Option<PathBuf>,
    pub agy_prompt_prefix: Option<String>,
    pub source_turns_count: usize,
    pub preview_text: String,
    pub payload_bytes: usize,
}

/// 根据目标引擎能力与已有对话账本，生成本轮所需的原生会话投影或官方安全降级载荷。
pub fn project_for_slot(
    ctx: &LaunchContext,
    transcript_path: &Path,
    member: &str,
    target_slot: &EngineSlot,
    synced_seq: u64,
    turn_id: &str,
    agy_bridge_installed: bool,
) -> ProjectedLaunch {
    let Ok(missing_turns) = transcript::read_member_turns_since(transcript_path, member, synced_seq)
    else {
        return ProjectedLaunch::default();
    };
    if missing_turns.is_empty() {
        return ProjectedLaunch::default();
    }
    let all_turns =
        transcript::read_member_turns_since(transcript_path, member, 0).unwrap_or_else(|_| missing_turns.clone());

    match ctx.target.engine {
        EngineKind::Pi => project_pi_with_fallback(ctx, target_slot, &all_turns, &missing_turns),
        EngineKind::Codex => project_codex_with_fallback(ctx, target_slot, &all_turns, &missing_turns),
        EngineKind::Claude => project_claude_with_fallback(ctx, target_slot, &all_turns, &missing_turns),
        EngineKind::Agy => {
            project_agy_checkpoint(ctx, target_slot, &missing_turns, turn_id, agy_bridge_installed)
        }
    }
}

fn project_pi_with_fallback(
    ctx: &LaunchContext,
    target_slot: &EngineSlot,
    all_turns: &[TranscriptTurn],
    missing_turns: &[TranscriptTurn],
) -> ProjectedLaunch {
    match jsonl::project_pi_session(
        &ctx.native_dir,
        &ctx.work_dir,
        ctx.native_session_id.as_deref(),
        all_turns,
        missing_turns,
    ) {
        Ok(res) => {
            let preview = format!(
                "{} turn(s) id={} file={}",
                res.turns_written,
                res.session_id,
                res.session_file.display()
            );
            ProjectedLaunch {
                channel: ProjectionChannel::PiNativeSession {
                    session_file: res.session_file.clone(),
                    session_id: res.session_id.clone(),
                    turns_written: res.turns_written,
                    appended: res.appended,
                },
                override_native_session_id: Some(res.session_id),
                override_pi_session_file: Some(res.session_file),
                source_turns_count: res.turns_written,
                preview_text: preview,
                payload_bytes: res.bytes_written,
                ..Default::default()
            }
        }
        Err(err) => fallback_system_context(
            "pi:--append-system-prompt",
            &ctx.work_dir,
            target_slot,
            missing_turns,
            &err,
        ),
    }
}

fn project_codex_with_fallback(
    ctx: &LaunchContext,
    target_slot: &EngineSlot,
    all_turns: &[TranscriptTurn],
    missing_turns: &[TranscriptTurn],
) -> ProjectedLaunch {
    let codex_home = ctx
        .env
        .get("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("CODEX_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .map(Ok)
        .unwrap_or_else(default_codex_home_dir);

    let outcome = codex_home.and_then(|home| jsonl::project_codex_rollout(&home, &ctx.work_dir, all_turns));
    match outcome {
        Ok(res) => {
            let preview = format!(
                "{} turn(s) thread_id={} file={}",
                res.turns_written,
                res.thread_id,
                res.rollout_file.display()
            );
            ProjectedLaunch {
                channel: ProjectionChannel::CodexNativeRollout {
                    rollout_file: res.rollout_file,
                    thread_id: res.thread_id.clone(),
                    turns_written: res.turns_written,
                },
                override_native_session_id: Some(res.thread_id),
                source_turns_count: res.turns_written,
                preview_text: preview,
                payload_bytes: res.bytes_written,
                ..Default::default()
            }
        }
        Err(err) => fallback_system_context(
            "codex:-c developer_instructions",
            &ctx.work_dir,
            target_slot,
            missing_turns,
            &err,
        ),
    }
}

fn project_claude_with_fallback(
    ctx: &LaunchContext,
    target_slot: &EngineSlot,
    all_turns: &[TranscriptTurn],
    missing_turns: &[TranscriptTurn],
) -> ProjectedLaunch {
    let claude_dir = ctx
        .env
        .get("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("CLAUDE_CONFIG_DIR")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .map(Ok)
        .unwrap_or_else(default_claude_config_dir);

    let outcome =
        claude_dir.and_then(|dir| jsonl::project_claude_session(&dir, &ctx.work_dir, all_turns));
    match outcome {
        Ok(res) => {
            let preview = format!(
                "{} turn(s) session_id={} file={}",
                res.turns_written,
                res.session_id,
                res.session_file.display()
            );
            ProjectedLaunch {
                channel: ProjectionChannel::ClaudeNativeSession {
                    session_file: res.session_file,
                    session_id: res.session_id.clone(),
                    turns_written: res.turns_written,
                },
                override_native_session_id: Some(res.session_id),
                source_turns_count: res.turns_written,
                preview_text: preview,
                payload_bytes: res.bytes_written,
                ..Default::default()
            }
        }
        Err(err) => fallback_system_context(
            "claude:--append-system-prompt",
            &ctx.work_dir,
            target_slot,
            missing_turns,
            &err,
        ),
    }
}

fn project_agy_checkpoint(
    ctx: &LaunchContext,
    target_slot: &EngineSlot,
    missing_turns: &[TranscriptTurn],
    turn_id: &str,
    agy_bridge_installed: bool,
) -> ProjectedLaunch {
    let Some((summary, count)) = checkpoint::build_checkpoint_summary(&ctx.work_dir, missing_turns, target_slot) else {
        return ProjectedLaunch::default();
    };

    if agy_bridge_installed {
        let payload_path = ctx
            .native_dir
            .join(format!("hook-{}-{}.json", ctx.member_name, turn_id));
        let payload = agy_bridge::AgyHookPayload {
            checkpoint_summary: summary.clone(),
            session_id: ctx.session_id.clone(),
            member: ctx.member_name.clone(),
            turns_summarized: count,
        };
        match agy_bridge::write_hook_payload(&payload_path, &payload) {
            Ok(bytes) => {
                return ProjectedLaunch {
                    channel: ProjectionChannel::AgyPreInvocationHook {
                        payload_file: payload_path.clone(),
                        turns_summarized: count,
                    },
                    agy_hook_payload_file: Some(payload_path),
                    source_turns_count: count,
                    preview_text: summary,
                    payload_bytes: bytes,
                    ..Default::default()
                };
            }
            Err(err) => {
                return agy_prompt_fallback(summary, count, &format!("hook write failed: {err}"));
            }
        }
    }

    agy_prompt_fallback(
        summary,
        count,
        "agy-bridge not installed (run `aperture setup agy-bridge`)",
    )
}

fn agy_prompt_fallback(summary: String, count: usize, reason: &str) -> ProjectedLaunch {
    let wrapped = format!(
        "<prior_session_checkpoint>\n{summary}\n</prior_session_checkpoint>\n\n[Current User Request]"
    );
    let bytes = wrapped.len();
    ProjectedLaunch {
        channel: ProjectionChannel::AgyPromptFallback {
            turns_summarized: count,
            reason: reason.to_string(),
        },
        agy_prompt_prefix: Some(wrapped),
        source_turns_count: count,
        preview_text: summary,
        payload_bytes: bytes,
        ..Default::default()
    }
}

fn fallback_system_context(
    mechanism: &str,
    work_dir: &Path,
    target_slot: &EngineSlot,
    missing_turns: &[TranscriptTurn],
    reason: &str,
) -> ProjectedLaunch {
    let Some((summary, count)) = checkpoint::build_checkpoint_summary(work_dir, missing_turns, target_slot) else {
        return ProjectedLaunch::default();
    };
    let bytes = summary.len();
    ProjectedLaunch {
        channel: ProjectionChannel::SystemContextFallback {
            mechanism: mechanism.to_string(),
            turns_summarized: count,
            reason: reason.to_string(),
        },
        system_context: Some(summary.clone()),
        source_turns_count: count,
        preview_text: summary,
        payload_bytes: bytes,
        ..Default::default()
    }
}

/// 生成合法 RFC 4122 v4 格式的 36 字符 UUID（纯标准库实现，无外部依赖）。
pub fn new_session_uuid() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = u128::from(NEXT_ID_SEQ.fetch_add(1, Ordering::Relaxed));
    let pid = u128::from(std::process::id());

    let mut hi = splitmix64((nanos as u64) ^ ((nanos >> 64) as u64) ^ ((pid as u64) << 16));
    let mut lo = splitmix64((seq as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ hi);
    // 设置 UUID version = 4 与 RFC 4122 variant = 10xx。
    hi = (hi & !0x0000_0000_0000_f000) | 0x0000_0000_0000_4000;
    lo = (lo & 0x3fff_ffff_ffff_ffff) | 0x8000_0000_0000_0000;

    let a = (hi >> 32) as u32;
    let b = ((hi >> 16) & 0xffff) as u16;
    let c = (hi & 0xffff) as u16;
    let d = ((lo >> 48) & 0xffff) as u16;
    let e = lo & 0x0000_ffff_ffff_ffff;
    format!("{a:08x}-{b:04x}-{c:04x}-{d:04x}-{e:012x}")
}

/// 生成 8 位十六进制节点 ID，供 Pi v3 对话树节点链接使用。
pub fn short_entry_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let seq = NEXT_ID_SEQ.fetch_add(1, Ordering::Relaxed);
    let v = splitmix64(nanos ^ seq.wrapping_mul(0xbf58_476d_1ce4_e5b9)) as u32;
    format!("{v:08x}")
}

/// 将 UNIX 秒时间戳格式化为标准 UTC ISO-8601 字符串（`YYYY-MM-DDTHH:MM:SS.000Z`）。
pub fn format_utc_iso8601(epoch_secs: u64) -> String {
    let (y, m, d, hh, mm, ss) = format_utc_ymd_hms(epoch_secs);
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}.000Z")
}

/// 分解 UNIX 秒时间戳为 UTC 年、月、日、时、分、秒（Howard Hinnant `civil_from_days` 算法）。
pub fn format_utc_ymd_hms(epoch_secs: u64) -> (i32, u32, u32, u32, u32, u32) {
    let days = (epoch_secs / 86_400) as i64;
    let secs_of_day = (epoch_secs % 86_400) as u32;
    let hh = secs_of_day / 3600;
    let mm = (secs_of_day % 3600) / 60;
    let ss = secs_of_day % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = (y + i64::from(m <= 2)) as i32;
    (year, m, d, hh, mm, ss)
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}
