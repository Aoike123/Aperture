//! 同级扁平 `@mention` 唤醒协调器（带确定性硬熔断上限）：
//! 严格维持 1 层扁平会话成员表（零递归子代理派发工具），将白板未读摘要经引擎 `system_context` 投递，
//! 保持 `transcript.jsonl` 中的对话轮次简短纯净，并在超过 `max_wakeups_per_round` 时立即熔断防乒乓死循环。

use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};

use crate::collab::board::{
    BoardPost, append_post, format_board_context, parse_mentions, read_posts_since,
};
use crate::engine::event::{AgentEvent, RunOptions, TurnStatus};
use crate::engine::rotate::{RotationOptions, run_member_turn};
use crate::engine::switcher::{RouteRequest, StaticSwitcher};
use crate::infra::paths::AperturePaths;
use crate::session::Session;
use crate::workspace::SharedWorkspace;

/// 单轮白板唤醒链的硬熔断配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakeupConfig {
    pub max_wakeups_per_round: usize,
}

impl Default for WakeupConfig {
    fn default() -> Self {
        Self {
            max_wakeups_per_round: 4,
        }
    }
}

/// 单次成员被 `@mention` 唤醒执行后的记录步骤。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakeupStep {
    pub hop: usize,
    pub triggered_by_seq: u64,
    pub member: String,
    pub status: TurnStatus,
    pub posted_seq: Option<u64>,
}

/// 一轮白板级联唤醒结束后的完整汇总报告。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakeupReport {
    pub steps: Vec<WakeupStep>,
    pub halted_by_limit: bool,
}

/// 从 `from_post_seq` 起扫描白板 `@mention`，按 FIFO 队列依次唤醒目标成员并回写答复，
/// 当待处理唤醒超出 `cfg.max_wakeups_per_round` 时确定性熔断退出。
#[allow(clippy::too_many_arguments)]
pub fn dispatch_board_wakeups(
    paths: &AperturePaths,
    ws: &SharedWorkspace,
    session: &mut Session,
    switcher: &StaticSwitcher,
    rotation: &RotationOptions,
    cfg: WakeupConfig,
    from_post_seq: u64,
    on_member_event: &mut dyn FnMut(&str, &AgentEvent),
) -> Result<WakeupReport, String> {
    let board_path = session.board_path(paths);
    let initial_cursor = from_post_seq.saturating_sub(1);
    let seed_posts = read_posts_since(&board_path, initial_cursor)?;
    if seed_posts.is_empty() {
        return Ok(WakeupReport {
            steps: Vec::new(),
            halted_by_limit: false,
        });
    }

    let valid_members = current_member_names(session);
    let mut last_seen_board_seq: BTreeMap<String, u64> = valid_members
        .iter()
        .map(|name| (name.clone(), initial_cursor))
        .collect();

    let mut queue: VecDeque<(u64, String)> = VecDeque::new();
    for post in &seed_posts {
        enqueue_post_mentions(&mut queue, post, &valid_members);
    }

    let mut steps = Vec::new();
    let mut halted_by_limit = false;

    while !queue.is_empty() {
        if steps.len() >= cfg.max_wakeups_per_round {
            halted_by_limit = true;
            break;
        }
        let Some((trig_seq, member_name)) = queue.pop_front() else {
            break;
        };
        if session.member(&member_name).is_none() {
            continue;
        }

        let cursor = last_seen_board_seq
            .get(&member_name)
            .copied()
            .unwrap_or(initial_cursor);
        let unread_posts = read_posts_since(&board_path, cursor)?;
        if let Some(latest) = unread_posts.last() {
            last_seen_board_seq.insert(member_name.clone(), latest.seq);
        }

        let route_req = RouteRequest {
            member_name: member_name.clone(),
            ..Default::default()
        };
        let run_opts = RunOptions {
            prompt: format!("Respond to board post #{trig_seq} addressed to @{member_name}."),
            system_context: format_board_context(&unread_posts, &member_name),
            ..Default::default()
        };

        let rot = run_member_turn(
            paths,
            ws,
            session,
            &member_name,
            switcher,
            &route_req,
            &run_opts,
            rotation,
            &mut |ev| on_member_event(&member_name, ev),
        )?;

        let mut posted_seq = None;
        if rot.result.status == TurnStatus::Completed && !rot.result.final_text.trim().is_empty() {
            let roster = current_member_names(session);
            let reply_post = append_post(
                &board_path,
                &member_name,
                rot.result.final_text.trim(),
                &roster,
            )?;
            last_seen_board_seq.insert(member_name.clone(), reply_post.seq);
            enqueue_post_mentions(&mut queue, &reply_post, &roster);
            posted_seq = Some(reply_post.seq);
        }

        steps.push(WakeupStep {
            hop: steps.len() + 1,
            triggered_by_seq: trig_seq,
            member: member_name,
            status: rot.result.status,
            posted_seq,
        });
    }

    Ok(WakeupReport {
        steps,
        halted_by_limit,
    })
}

fn current_member_names(session: &Session) -> Vec<String> {
    session.members.iter().map(|m| m.name.clone()).collect()
}

fn enqueue_post_mentions(
    queue: &mut VecDeque<(u64, String)>,
    post: &BoardPost,
    valid_members: &[String],
) {
    let mut targets = Vec::new();
    for m in &post.mentions {
        if m != &post.author && valid_members.contains(m) && !targets.contains(m) {
            targets.push(m.clone());
        }
    }
    for parsed in parse_mentions(&post.body, valid_members, &post.author) {
        if !targets.contains(&parsed) {
            targets.push(parsed);
        }
    }

    for target in targets {
        if !queue.iter().any(|(_, queued_member)| queued_member == &target) {
            queue.push_back((post.seq, target));
        }
    }
}
