//! 会话级纯净可见对话账本（`transcript.jsonl`）：
//! 仅按顺序记录每个成员每轮完成后的「用户原话 + 助手可见正文」（不含私有思考链和系统模板），
//! 供跨引擎/跨号池切换时提炼增量上下文。

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::infra::paths::{now_epoch_secs, validate_safe_id};

/// 对话账本中的单轮纯净记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptTurn {
    pub seq: u64,
    pub timestamp_epoch_secs: u64,
    pub member: String,
    /// 该轮实际执行成功的槽位（例如 `pi:default`、`codex:acct-1`）。
    pub slot: String,
    pub user_prompt: String,
    pub assistant_text: String,
}

/// 读取会话中的全部可见对话轮次；文件尚未创建时直接返回空列表（懒创建）。
pub fn read_all_turns(transcript_path: &Path) -> Result<Vec<TranscriptTurn>, String> {
    if !transcript_path.is_file() {
        return Ok(Vec::new());
    }
    let raw = fs::read_to_string(transcript_path)
        .map_err(|e| format!("failed to read transcript {}: {e}", transcript_path.display()))?;
    let mut turns = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let item: TranscriptTurn = serde_json::from_str(trimmed).map_err(|e| {
            format!(
                "invalid transcript JSONL at {} line {}: {e}",
                transcript_path.display(),
                idx + 1
            )
        })?;
        turns.push(item);
    }
    Ok(turns)
}

/// 读取指定成员在 `after_seq` 之后新增的可见对话轮次（按顺序从旧到新返回）。
pub fn read_member_turns_since(
    transcript_path: &Path,
    member: &str,
    after_seq: u64,
) -> Result<Vec<TranscriptTurn>, String> {
    let all = read_all_turns(transcript_path)?;
    Ok(all
        .into_iter()
        .filter(|t| t.member == member && t.seq > after_seq)
        .collect())
}

/// 向 `transcript.jsonl` 末尾追加一轮成功对话，返回含递增 `seq` 的完整记录。
pub fn append_turn(
    transcript_path: &Path,
    member: &str,
    slot: &str,
    user_prompt: &str,
    assistant_text: &str,
) -> Result<TranscriptTurn, String> {
    validate_safe_id(member, "member")?;
    if let Some(parent) = transcript_path.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            format!(
                "failed to create transcript dir {}: {e}",
                parent.display()
            )
        })?;
    }

    let existing = read_all_turns(transcript_path)?;
    let next_seq = existing.last().map(|t| t.seq + 1).unwrap_or(1);

    let turn = TranscriptTurn {
        seq: next_seq,
        timestamp_epoch_secs: now_epoch_secs(),
        member: member.to_string(),
        slot: slot.to_string(),
        user_prompt: user_prompt.to_string(),
        assistant_text: assistant_text.to_string(),
    };

    let json_line = serde_json::to_string(&turn)
        .map_err(|e| format!("failed to serialize transcript turn: {e}"))?;
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(transcript_path)
        .map_err(|e| format!("failed to open transcript {}: {e}", transcript_path.display()))?;
    writeln!(file, "{json_line}").map_err(|e| {
        format!(
            "failed to append transcript {}: {e}",
            transcript_path.display()
        )
    })?;

    Ok(turn)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn transcript_is_lazy_filters_by_member_and_after_seq() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("aperture-transcript-unit-{nanos}"));
        let file = dir.join("sessions/s1/transcript.jsonl");

        assert!(read_all_turns(&file).unwrap().is_empty());
        assert!(!file.exists());

        let t1 = append_turn(&file, "main", "pi:default", "你好", "收到").unwrap();
        let t2 = append_turn(&file, "reviewer", "codex:default", "审阅", "通过").unwrap();
        let t3 = append_turn(&file, "main", "codex:acct-1", "改测试", "已改").unwrap();

        assert_eq!(t1.seq, 1);
        assert_eq!(t2.seq, 2);
        assert_eq!(t3.seq, 3);

        let main_all = read_member_turns_since(&file, "main", 0).unwrap();
        assert_eq!(main_all.len(), 2);
        assert_eq!(main_all[0].user_prompt, "你好");
        assert_eq!(main_all[1].user_prompt, "改测试");

        let main_delta = read_member_turns_since(&file, "main", 1).unwrap();
        assert_eq!(main_delta.len(), 1);
        assert_eq!(main_delta[0].seq, 3);

        let _ = fs::remove_dir_all(&dir);
    }
}
