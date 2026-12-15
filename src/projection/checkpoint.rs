//! 投影层结构化检查点与通用资产提炼器：
//! 根据 `transcript.jsonl` 中的纯净可见对话与工作区未提交改动，确定性生成接近原生压缩会话的
//! `[Session Checkpoint Summary]`，供需要摘要投递（如 `agy` PreInvocation 钩子）或失败降级时使用；
//! 彻底保持 `user_prompt` 纯净，且绝不接触或暴露任何白板。

use std::path::{Path, PathBuf};

use crate::engine::runner::truncate_chars;
use crate::engine::switcher::EngineSlot;
use crate::infra::git;
use crate::session::transcript::{self, TranscriptTurn};

const MAX_CONTEXT_TURNS: usize = 10;
const MAX_TURN_USER_CHARS: usize = 500;
const MAX_TURN_ASSISTANT_CHARS: usize = 900;
const MAX_TOTAL_CONTEXT_CHARS: usize = 4500;
const MAX_GIT_SECTION_CHARS: usize = 800;

/// 为单轮执行提炼出的结构化通用资产（由各引擎适配器翻译进各自原生通道）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnAssets {
    /// 若无需跨槽位补充背景（如首轮起步或同槽位原生续聊）则为 `None`；
    /// 非 `None` 时通过目标引擎的系统/规则原生通道注入，绝不污染用户输入。
    pub system_context: Option<String>,
    /// 本次提炼覆盖了多少轮先前的纯可见对话。
    pub source_turns_count: usize,
    /// 本轮需挂载的技能路径列表。
    pub skill_paths: Vec<PathBuf>,
}

/// 将给定纯净对话轮次与工作区未提交变动确定性提炼为结构化会话检查点摘要；
/// 若输入轮次为空则返回 `None`。
pub fn build_checkpoint_summary(
    work_dir: &Path,
    turns: &[TranscriptTurn],
    target_slot: &EngineSlot,
) -> Option<(String, usize)> {
    if turns.is_empty() {
        return None;
    }

    let kept_slice: &[TranscriptTurn] = if turns.len() > MAX_CONTEXT_TURNS {
        &turns[turns.len() - MAX_CONTEXT_TURNS..]
    } else {
        turns
    };
    let omitted_by_count = turns.len().saturating_sub(kept_slice.len());

    let mut turn_blocks = Vec::new();
    let mut running_len = 0usize;
    for turn in kept_slice.iter().rev() {
        let block = format!(
            "### Turn #{} ({})\nUser: {}\nAssistant: {}",
            turn.seq,
            turn.slot,
            truncate_chars(turn.user_prompt.trim(), MAX_TURN_USER_CHARS),
            truncate_chars(turn.assistant_text.trim(), MAX_TURN_ASSISTANT_CHARS),
        );
        if !turn_blocks.is_empty() && running_len + block.chars().count() > MAX_TOTAL_CONTEXT_CHARS
        {
            break;
        }
        running_len += block.chars().count();
        turn_blocks.push(block);
    }
    turn_blocks.reverse();

    let total_omitted = omitted_by_count + kept_slice.len().saturating_sub(turn_blocks.len());
    let mut header = format!(
        "[Session Checkpoint Summary]\nTarget slot: {target_slot}\nCarried turns: {}\n\
         Note: This compacted checkpoint carries prior visible turns from the same workspace; \
         the current user request arrives separately.",
        turn_blocks.len()
    );
    if total_omitted > 0 {
        header.push_str(&format!(
            "\n({total_omitted} earlier turn(s) omitted for brevity.)"
        ));
    }

    let mut sections = vec![
        header,
        format!("## Prior Conversation Turns\n{}", turn_blocks.join("\n\n")),
    ];

    // 仅当 Worktree 当前确有未提交改动时补充客观 Git 现状；干净工作区绝不注入多余片段。
    if let Ok(status) = git::status_short(work_dir) {
        if !status.is_empty() {
            let mut git_block = format!(
                "## Workspace Uncommitted Changes\nstatus:\n{}",
                truncate_chars(&status, MAX_GIT_SECTION_CHARS)
            );
            if let Ok(diff) = git::diff_stat(work_dir) {
                if !diff.is_empty() {
                    git_block.push_str("\ndiff --stat:\n");
                    git_block.push_str(&truncate_chars(&diff, MAX_GIT_SECTION_CHARS));
                }
            }
            sections.push(git_block);
        }
    }

    Some((sections.join("\n\n"), turn_blocks.len()))
}

/// 为即将上场的 `target_slot` 提炼缺失的可见对话上下文与脏区现实；
/// 若该槽位已同步到最新对话序号（或尚无任何前序对话），直接返回 `system_context: None`。
pub fn extract_cross_slot_assets(
    work_dir: &Path,
    transcript_path: &Path,
    member: &str,
    target_slot: &EngineSlot,
    synced_seq: u64,
    skill_paths: Vec<PathBuf>,
) -> TurnAssets {
    let Ok(missing_turns) = transcript::read_member_turns_since(transcript_path, member, synced_seq)
    else {
        return TurnAssets {
            system_context: None,
            source_turns_count: 0,
            skill_paths,
        };
    };

    match build_checkpoint_summary(work_dir, &missing_turns, target_slot) {
        Some((summary, count)) => TurnAssets {
            system_context: Some(summary),
            source_turns_count: count,
            skill_paths,
        },
        None => TurnAssets {
            system_context: None,
            source_turns_count: 0,
            skill_paths,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::switcher::EngineKind;
    use crate::infra::process::headless_command;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn git_ok(dir: &Path, args: &[&str]) {
        let out = headless_command("git").arg("-C").arg(dir).args(args).output().unwrap();
        assert!(out.status.success(), "git {:?} failed", args);
    }

    #[test]
    fn returns_none_when_synced_and_extracts_clean_context_without_board() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("aperture-assets-unit-{nanos}"));
        let repo = root.join("repo");
        fs::create_dir_all(&repo).unwrap();
        git_ok(&repo, &["init"]);
        git_ok(&repo, &["config", "user.name", "Test"]);
        git_ok(&repo, &["config", "user.email", "test@local"]);
        fs::write(repo.join("README.md"), "v1\n").unwrap();
        git_ok(&repo, &["add", "."]);
        git_ok(&repo, &["commit", "-m", "init"]);

        let transcript = root.join("transcript.jsonl");
        let t1 = transcript::append_turn(&transcript, "main", "pi:default", "检查架构", "已梳理完毕").unwrap();
        let target = EngineSlot::default_for(EngineKind::Codex);

        // 若已同步到最新序号（例如同槽位续聊），必须绝对纯净零注入。
        let synced = extract_cross_slot_assets(&repo, &transcript, "main", &target, t1.seq, Vec::new());
        assert_eq!(synced.system_context, None);
        assert_eq!(synced.source_turns_count, 0);

        // 干净工作区下切槽位：有结构化检查点背景，不含冗余 Git 段落。
        let clean = extract_cross_slot_assets(&repo, &transcript, "main", &target, 0, Vec::new());
        let ctx_clean = clean.system_context.unwrap();
        assert_eq!(clean.source_turns_count, 1);
        assert!(ctx_clean.contains("[Session Checkpoint Summary]"));
        assert!(ctx_clean.contains("## Prior Conversation Turns"));
        assert!(ctx_clean.contains("User: 检查架构"));
        assert!(ctx_clean.contains("Assistant: 已梳理完毕"));
        assert!(!ctx_clean.contains("## Workspace Uncommitted Changes"));
        assert!(!ctx_clean.contains("board.jsonl"));

        // Worktree 出现脏改动后切槽位：按需补充客观 Git 变更。
        fs::write(repo.join("README.md"), "v2-modified\n").unwrap();
        let dirty = extract_cross_slot_assets(&repo, &transcript, "main", &target, 0, Vec::new());
        let ctx_dirty = dirty.system_context.unwrap();
        assert!(ctx_dirty.contains("## Workspace Uncommitted Changes"));
        assert!(ctx_dirty.contains("README.md"));

        let _ = fs::remove_dir_all(&root);
    }
}
