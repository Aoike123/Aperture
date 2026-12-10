//! 原生会话 JSONL 合成与回读校验器：
//! 负责为 `pi`（v3 会话树 JSONL）、`codex`（独立 `rollout-*.jsonl`）与 `claude`（项目级 `uuid` 链 JSONL）
//! 写入可被各自 CLI 原生恢复的多轮可见交互历史，并在写盘后执行严格回读校验。

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value as JsonValue, json};

use crate::projection::{
    format_utc_iso8601, format_utc_ymd_hms, new_session_uuid, short_entry_id,
};
use crate::infra::paths::{atomic_write_text_file, now_epoch_secs, strip_verbatim_prefix};
use crate::session::transcript::TranscriptTurn;

/// Pi 原生会话投影结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiProjectionOutcome {
    pub session_file: PathBuf,
    pub session_id: String,
    pub turns_written: usize,
    pub appended: bool,
    pub bytes_written: usize,
}

/// Codex 原生 Rollout 投影结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexProjectionOutcome {
    pub rollout_file: PathBuf,
    pub thread_id: String,
    pub turns_written: usize,
    pub bytes_written: usize,
}

/// Claude Code 原生项目会话投影结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeProjectionOutcome {
    pub session_file: PathBuf,
    pub session_id: String,
    pub turns_written: usize,
    pub bytes_written: usize,
}

/// 将对话历史写入或增量追加至 Pi v3 原生会话 JSONL 文件，并执行回读校验：
/// - 若在 `native_dir` 中找到与 `existing_session_id` 匹配的会话文件，则从最后一个树节点 `id` 起追加 `missing_turns`；
/// - 否则生成全新 v3 会话文件并写入完整 `all_turns`。
pub fn project_pi_session(
    native_dir: &Path,
    work_dir: &Path,
    existing_session_id: Option<&str>,
    all_turns: &[TranscriptTurn],
    missing_turns: &[TranscriptTurn],
) -> Result<PiProjectionOutcome, String> {
    if let Some(target_id) = existing_session_id {
        if let Some(found_file) = find_pi_session_file(native_dir, target_id) {
            return append_pi_session_file(&found_file, target_id, missing_turns);
        }
    }
    create_pi_session_file(native_dir, work_dir, all_turns)
}

fn find_pi_session_file(native_dir: &Path, target_id: &str) -> Option<PathBuf> {
    if !native_dir.is_dir() {
        return None;
    }
    let mut stack = vec![native_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
                continue;
            }
            if let Ok(raw) = fs::read_to_string(&path) {
                if let Some(first_line) = raw.lines().find(|l| !l.trim().is_empty()) {
                    if let Ok(val) = serde_json::from_str::<JsonValue>(first_line) {
                        if val.get("type").and_then(JsonValue::as_str) == Some("session")
                            && val.get("id").and_then(JsonValue::as_str) == Some(target_id)
                        {
                            return Some(path);
                        }
                    }
                }
            }
        }
    }
    None
}

fn append_pi_session_file(
    session_file: &Path,
    session_id: &str,
    missing_turns: &[TranscriptTurn],
) -> Result<PiProjectionOutcome, String> {
    let raw = fs::read_to_string(session_file)
        .map_err(|e| format!("failed to read pi session {}: {e}", session_file.display()))?;
    let mut lines: Vec<String> = Vec::new();
    let mut existing_ids: HashSet<String> = HashSet::new();
    let mut last_id: Option<String> = None;
    let mut old_msg_count = 0usize;

    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val: JsonValue = serde_json::from_str(trimmed).map_err(|e| {
            format!(
                "invalid pi JSONL at {} line {}: {e}",
                session_file.display(),
                idx + 1
            )
        })?;
        if val.get("type").and_then(JsonValue::as_str) == Some("message") {
            old_msg_count += 1;
        }
        if let Some(id) = val.get("id").and_then(JsonValue::as_str) {
            existing_ids.insert(id.to_string());
            last_id = Some(id.to_string());
        }
        lines.push(trimmed.to_string());
    }

    append_pi_turns(&mut lines, &mut existing_ids, &mut last_id, missing_turns)?;
    let content = format!("{}\n", lines.join("\n"));
    let bytes_written = content.len();
    atomic_write_text_file(session_file, &content)?;
    verify_pi_session_file(session_file, session_id, old_msg_count + missing_turns.len() * 2)?;

    Ok(PiProjectionOutcome {
        session_file: session_file.to_path_buf(),
        session_id: session_id.to_string(),
        turns_written: missing_turns.len(),
        appended: true,
        bytes_written,
    })
}

fn create_pi_session_file(
    native_dir: &Path,
    work_dir: &Path,
    turns: &[TranscriptTurn],
) -> Result<PiProjectionOutcome, String> {
    if turns.is_empty() {
        return Err("cannot create pi session from empty turns".to_string());
    }
    let session_id = new_session_uuid();
    let now = now_epoch_secs();
    let (y, m, d, hh, mm, ss) = format_utc_ymd_hms(now);
    let filename = format!("{y:04}-{m:02}-{d:02}T{hh:02}-{mm:02}-{ss:02}Z_{session_id}.jsonl");
    let session_file = native_dir.join(filename);
    let cwd = strip_verbatim_prefix(work_dir).to_string_lossy().into_owned();

    let header = json!({
        "type": "session",
        "version": 3,
        "id": session_id,
        "timestamp": format_utc_iso8601(now),
        "cwd": cwd,
    });
    let mut lines = vec![to_json_line(&header, "pi header")?];
    let mut existing_ids = HashSet::new();
    let mut last_id = None;
    append_pi_turns(&mut lines, &mut existing_ids, &mut last_id, turns)?;

    let content = format!("{}\n", lines.join("\n"));
    let bytes_written = content.len();
    atomic_write_text_file(&session_file, &content)?;
    verify_pi_session_file(&session_file, &session_id, turns.len() * 2)?;

    Ok(PiProjectionOutcome {
        session_file,
        session_id,
        turns_written: turns.len(),
        appended: false,
        bytes_written,
    })
}

fn append_pi_turns(
    lines: &mut Vec<String>,
    used_ids: &mut HashSet<String>,
    parent_id: &mut Option<String>,
    turns: &[TranscriptTurn],
) -> Result<(), String> {
    for turn in turns {
        let user_id = next_unique_short_id(used_ids);
        let iso = format_utc_iso8601(turn.timestamp_epoch_secs);
        let msg_ms = turn.timestamp_epoch_secs.saturating_mul(1000);
        let user_entry = json!({
            "type": "message",
            "id": user_id,
            "parentId": parent_id.as_deref(),
            "timestamp": iso,
            "message": {
                "role": "user",
                "content": turn.user_prompt,
                "timestamp": msg_ms,
            }
        });
        lines.push(to_json_line(&user_entry, "pi user turn")?);
        *parent_id = Some(user_id);

        let asst_id = next_unique_short_id(used_ids);
        let asst_entry = json!({
            "type": "message",
            "id": asst_id,
            "parentId": parent_id.as_deref(),
            "timestamp": iso,
            "message": {
                "role": "assistant",
                "content": [{ "type": "text", "text": turn.assistant_text }],
                "api": "aperture-projection",
                "provider": "aperture",
                "model": "handoff",
                "usage": {
                    "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0,
                    "cost": { "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0 }
                },
                "stopReason": "stop",
                "timestamp": msg_ms,
            }
        });
        lines.push(to_json_line(&asst_entry, "pi assistant turn")?);
        *parent_id = Some(asst_id);
    }
    Ok(())
}

fn verify_pi_session_file(path: &Path, expected_id: &str, expected_msgs: usize) -> Result<(), String> {
    let entries = read_jsonl_lines(path, "pi")?;
    let header_ok = entries.first().is_some_and(|val| {
        val.get("type").and_then(JsonValue::as_str) == Some("session")
            && val.get("version").and_then(JsonValue::as_u64) == Some(3)
            && val.get("id").and_then(JsonValue::as_str) == Some(expected_id)
    });
    let msg_count = entries
        .iter()
        .skip(1)
        .filter(|v| v.get("type").and_then(JsonValue::as_str) == Some("message"))
        .count();
    if !header_ok || msg_count != expected_msgs {
        return Err(format!(
            "pi session verification mismatch at {}: header_ok={header_ok}, msgs={msg_count}/{expected_msgs}",
            path.display()
        ));
    }
    Ok(())
}

/// 将完整可见对话历史合成为独立 Codex `rollout-*.jsonl`（绝不修改任何 SQLite 数据库），并执行回读校验。
pub fn project_codex_rollout(
    codex_home: &Path,
    work_dir: &Path,
    turns: &[TranscriptTurn],
) -> Result<CodexProjectionOutcome, String> {
    if turns.is_empty() {
        return Err("cannot create codex rollout from empty turns".to_string());
    }
    let thread_id = new_session_uuid();
    let now = now_epoch_secs();
    let (y, m, d, hh, mm, ss) = format_utc_ymd_hms(now);
    let rollout_file = codex_home
        .join("sessions")
        .join(format!("{y:04}"))
        .join(format!("{m:02}"))
        .join(format!("{d:02}"))
        .join(format!("rollout-{y:04}-{m:02}-{d:02}T{hh:02}-{mm:02}-{ss:02}-{thread_id}.jsonl"));

    let cwd = strip_verbatim_prefix(work_dir).to_string_lossy().into_owned();
    let meta = json!({
        "timestamp": format_utc_iso8601(now),
        "type": "session_meta",
        "payload": {
            "id": thread_id,
            "timestamp": format_utc_iso8601(now),
            "cwd": cwd,
            "originator": "codex_exec",
            "cli_version": "0.169.0",
            "source": "exec"
        }
    });
    let mut lines = vec![to_json_line(&meta, "codex session_meta")?];

    for turn in turns {
        let iso = format_utc_iso8601(turn.timestamp_epoch_secs);
        let user_item = json!({
            "timestamp": iso,
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": turn.user_prompt }]
            }
        });
        let asst_item = json!({
            "timestamp": iso,
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": turn.assistant_text }]
            }
        });
        lines.push(to_json_line(&user_item, "codex user item")?);
        lines.push(to_json_line(&asst_item, "codex assistant item")?);
    }

    let content = format!("{}\n", lines.join("\n"));
    let bytes_written = content.len();
    atomic_write_text_file(&rollout_file, &content)?;
    verify_codex_rollout(&rollout_file, &thread_id, turns.len() * 2)?;

    Ok(CodexProjectionOutcome {
        rollout_file,
        thread_id,
        turns_written: turns.len(),
        bytes_written,
    })
}

fn verify_codex_rollout(path: &Path, expected_id: &str, expected_msgs: usize) -> Result<(), String> {
    let entries = read_jsonl_lines(path, "codex")?;
    let meta_ok = entries.first().is_some_and(|val| {
        val.get("type").and_then(JsonValue::as_str) == Some("session_meta")
            && val
                .get("payload")
                .and_then(|p| p.get("id"))
                .and_then(JsonValue::as_str)
                == Some(expected_id)
    });
    let msg_count = entries
        .iter()
        .skip(1)
        .filter(|v| v.get("type").and_then(JsonValue::as_str) == Some("response_item"))
        .count();
    if !meta_ok || msg_count != expected_msgs {
        return Err(format!(
            "codex rollout verification mismatch at {}: meta_ok={meta_ok}, msgs={msg_count}/{expected_msgs}",
            path.display()
        ));
    }
    Ok(())
}

/// 按 Claude Code 目录命名规则将工作区绝对路径编码为 `projects/<encoded>` 子目录名。
pub fn encode_claude_project_dir(work_dir: &Path) -> String {
    let clean = strip_verbatim_prefix(work_dir);
    let raw = clean.to_string_lossy();
    raw.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '-'
            }
        })
        .collect()
}

/// 将完整可见对话历史合成为 Claude Code 原生项目 JSONL（含 `uuid` / `parentUuid` 链表），并执行回读校验。
pub fn project_claude_session(
    claude_config_dir: &Path,
    work_dir: &Path,
    turns: &[TranscriptTurn],
) -> Result<ClaudeProjectionOutcome, String> {
    if turns.is_empty() {
        return Err("cannot create claude session from empty turns".to_string());
    }
    let session_id = new_session_uuid();
    let encoded_dir = encode_claude_project_dir(work_dir);
    let session_file = claude_config_dir
        .join("projects")
        .join(encoded_dir)
        .join(format!("{session_id}.jsonl"));
    let cwd = strip_verbatim_prefix(work_dir).to_string_lossy().into_owned();

    let mut lines = Vec::with_capacity(turns.len() * 2);
    let mut parent_uuid: Option<String> = None;

    for turn in turns {
        let iso = format_utc_iso8601(turn.timestamp_epoch_secs);
        let u_uuid = new_session_uuid();
        let user_entry = json!({
            "type": "user",
            "uuid": u_uuid,
            "parentUuid": parent_uuid.as_deref(),
            "isSidechain": false,
            "userType": "external",
            "cwd": cwd,
            "sessionId": session_id,
            "version": "2.1.0",
            "timestamp": iso,
            "message": {
                "role": "user",
                "content": turn.user_prompt,
            }
        });
        lines.push(to_json_line(&user_entry, "claude user entry")?);
        parent_uuid = Some(u_uuid);

        let a_uuid = new_session_uuid();
        let asst_entry = json!({
            "type": "assistant",
            "uuid": a_uuid,
            "parentUuid": parent_uuid.as_deref(),
            "isSidechain": false,
            "userType": "external",
            "cwd": cwd,
            "sessionId": session_id,
            "version": "2.1.0",
            "timestamp": iso,
            "message": {
                "id": format!("msg_{}", short_entry_id()),
                "type": "message",
                "role": "assistant",
                "model": "claude-handoff",
                "content": [{ "type": "text", "text": turn.assistant_text }],
                "stop_reason": "end_turn",
            }
        });
        lines.push(to_json_line(&asst_entry, "claude assistant entry")?);
        parent_uuid = Some(a_uuid);
    }

    let content = format!("{}\n", lines.join("\n"));
    let bytes_written = content.len();
    atomic_write_text_file(&session_file, &content)?;
    verify_claude_session(&session_file, &session_id, turns.len() * 2)?;

    Ok(ClaudeProjectionOutcome {
        session_file,
        session_id,
        turns_written: turns.len(),
        bytes_written,
    })
}

fn verify_claude_session(path: &Path, expected_id: &str, expected_msgs: usize) -> Result<(), String> {
    let entries = read_jsonl_lines(path, "claude")?;
    let mut prev_uuid: Option<String> = None;
    for (idx, val) in entries.iter().enumerate() {
        if val.get("sessionId").and_then(JsonValue::as_str) != Some(expected_id) {
            return Err(format!("claude sessionId mismatch at line {}", idx + 1));
        }
        let parent = val.get("parentUuid").and_then(JsonValue::as_str);
        if parent != prev_uuid.as_deref() {
            return Err(format!("claude parentUuid chain broken at line {}", idx + 1));
        }
        let uuid = val
            .get("uuid")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| format!("missing uuid at claude line {}", idx + 1))?;
        prev_uuid = Some(uuid.to_string());
    }
    if entries.len() != expected_msgs {
        return Err(format!(
            "claude message count mismatch at {}: {}/{expected_msgs}",
            path.display(),
            entries.len()
        ));
    }
    Ok(())
}

fn to_json_line(val: &JsonValue, label: &str) -> Result<String, String> {
    serde_json::to_string(val).map_err(|e| format!("failed to serialize {label}: {e}"))
}

fn read_jsonl_lines(path: &Path, label: &str) -> Result<Vec<JsonValue>, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("read-back verify failed for {}: {e}", path.display()))?;
    let mut out = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val: JsonValue = serde_json::from_str(trimmed).map_err(|e| {
            format!(
                "corrupt {label} JSONL line {} in {}: {e}",
                idx + 1,
                path.display()
            )
        })?;
        out.push(val);
    }
    Ok(out)
}

fn next_unique_short_id(used: &mut HashSet<String>) -> String {
    loop {
        let id = short_entry_id();
        if used.insert(id.clone()) {
            return id;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn sample_turn(seq: u64, slot: &str, u: &str, a: &str) -> TranscriptTurn {
        TranscriptTurn {
            seq,
            timestamp_epoch_secs: 1_796_900_000 + seq,
            member: "main".to_string(),
            slot: slot.to_string(),
            user_prompt: u.to_string(),
            assistant_text: a.to_string(),
        }
    }

    #[test]
    fn projects_and_appends_pi_v3_jsonl_with_tree_links() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("aperture-proj-pi-{nanos}"));
        let native_dir = root.join("native/pi");
        let work_dir = root.join("repo");

        let t1 = sample_turn(1, "codex:default", "查看现状", "已完成盘点");
        let created = project_pi_session(&native_dir, &work_dir, None, &[t1.clone()], &[t1]).unwrap();
        assert!(!created.appended);
        assert_eq!(created.turns_written, 1);

        let t2 = sample_turn(2, "claude:default", "补充测试", "测试已补");
        let appended = project_pi_session(
            &native_dir,
            &work_dir,
            Some(&created.session_id),
            &[sample_turn(1, "codex:default", "查看现状", "已完成盘点"), t2.clone()],
            &[t2],
        )
        .unwrap();
        assert!(appended.appended);
        assert_eq!(appended.session_file, created.session_file);
        assert_eq!(appended.turns_written, 1);

        let raw = fs::read_to_string(&appended.session_file).unwrap();
        let lines: Vec<JsonValue> = raw.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[1]["parentId"], JsonValue::Null);
        assert_eq!(lines[2]["parentId"], lines[1]["id"]);
        assert_eq!(lines[3]["parentId"], lines[2]["id"]);
        assert_eq!(lines[4]["parentId"], lines[3]["id"]);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn projects_codex_rollout_and_claude_project_jsonl_cleanly() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("aperture-proj-cc-codex-{nanos}"));
        let work_dir = Path::new(r"D:\Code\Agent\Aperture");
        let turns = vec![
            sample_turn(1, "pi:default", "问题一", "回答一"),
            sample_turn(2, "agy:default", "问题二", "回答二"),
        ];

        let codex_res = project_codex_rollout(&root.join("codex-home"), work_dir, &turns).unwrap();
        assert_eq!(codex_res.turns_written, 2);
        assert!(codex_res.rollout_file.is_file());
        assert!(!root.join("codex-home/state_5.sqlite").exists());

        assert_eq!(
            encode_claude_project_dir(work_dir),
            "D--Code-Agent-Aperture"
        );
        let cc_res = project_claude_session(&root.join("claude-cfg"), work_dir, &turns).unwrap();
        assert_eq!(cc_res.turns_written, 2);
        assert!(cc_res.session_file.to_string_lossy().contains("D--Code-Agent-Aperture"));

        let _ = fs::remove_dir_all(&root);
    }
}
