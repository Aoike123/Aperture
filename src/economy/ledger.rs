//! 确定性算力经济与号池配额冷却账本（`~/.aperture/economy/`）：
//! - `state.toml`：人类可读的各槽位健康度、指数退避冷却与累计轮次统计（原子落盘）；
//! - `usage.jsonl`：按轮次懒追加的轻量用量流水，绝不引入 SQLite 或模型侧提示词说教。

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::engine::event::TurnStatus;
use crate::engine::switcher::EngineSlot;
use crate::infra::paths::{AperturePaths, atomic_write_text_file, now_epoch_secs};

const QUOTA_BASE_COOLDOWN_SECS: u64 = 300;
const QUOTA_MAX_COOLDOWN_SECS: u64 = 3_600;
const TRANSIENT_STEP_COOLDOWN_SECS: u64 = 60;
const TRANSIENT_MAX_COOLDOWN_SECS: u64 = 300;
const MAX_RETRY_AFTER_SECS: u64 = 86_400;

/// 返回 `~/.aperture/economy` 目录路径（纯路径拼接，绝不提前建目录）。
pub fn economy_dir(paths: &AperturePaths) -> PathBuf {
    paths.root().join("economy")
}

/// 返回 `~/.aperture/economy/state.toml` 路径。
pub fn economy_state_file(paths: &AperturePaths) -> PathBuf {
    economy_dir(paths).join("state.toml")
}

/// 返回 `~/.aperture/economy/usage.jsonl` 路径。
pub fn economy_usage_file(paths: &AperturePaths) -> PathBuf {
    economy_dir(paths).join("usage.jsonl")
}

/// 槽位在某一时刻的只读路由健康状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SlotHealth {
    Healthy,
    Cooldown {
        until_epoch_secs: u64,
        reason: String,
    },
    AuthBlocked {
        reason: String,
    },
}

/// `economy/state.toml` 中单个槽位（`engine:profile`）的持久化配额与健康记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotQuotaRecord {
    pub slot: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooldown_until_epoch_secs: Option<u64>,
    #[serde(default)]
    pub auth_blocked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default)]
    pub consecutive_failures: u32,
    #[serde(default)]
    pub completed_turns: u64,
    #[serde(default)]
    pub failed_turns: u64,
    #[serde(default)]
    pub total_output_chars: u64,
    #[serde(default)]
    pub updated_at_epoch_secs: u64,
}

impl SlotQuotaRecord {
    fn new(slot: String, now_secs: u64) -> Self {
        Self {
            slot,
            cooldown_until_epoch_secs: None,
            auth_blocked: false,
            last_error: None,
            consecutive_failures: 0,
            completed_turns: 0,
            failed_turns: 0,
            total_output_chars: 0,
            updated_at_epoch_secs: now_secs,
        }
    }
}

/// `economy/usage.jsonl` 中单轮调用的懒追加流水记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageEntry {
    pub timestamp_epoch_secs: u64,
    pub session_id: String,
    pub member: String,
    pub turn_id: String,
    pub slot: String,
    pub status: TurnStatus,
    pub duration_ms: u64,
    pub prompt_chars: usize,
    pub output_chars: usize,
    pub thinking_chars: usize,
}

/// 算力经济与号池冷却账本。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EconomyLedger {
    #[serde(default)]
    records: Vec<SlotQuotaRecord>,
}

impl EconomyLedger {
    /// 加载 `economy/state.toml`；若文件尚未生成则直接返回空默认账本（100% 懒创建）。
    pub fn load(paths: &AperturePaths) -> Result<Self, String> {
        let state_file = economy_state_file(paths);
        if !state_file.is_file() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(&state_file)
            .map_err(|e| format!("failed to read economy state {}: {e}", state_file.display()))?;
        toml::from_str(&raw)
            .map_err(|e| format!("invalid economy state {}: {e}", state_file.display()))
    }

    /// 将当前账本状态原子写入 `economy/state.toml`。
    pub fn save(&self, paths: &AperturePaths) -> Result<(), String> {
        let state_file = economy_state_file(paths);
        let toml_text = toml::to_string_pretty(self)
            .map_err(|e| format!("failed to serialize economy state: {e}"))?;
        atomic_write_text_file(&state_file, &toml_text)
    }

    /// 返回当前已记录的全部槽位配额状态切片。
    pub fn records(&self) -> &[SlotQuotaRecord] {
        &self.records
    }

    /// 评估指定槽位在 `now_secs` 时刻的健康度；冷却到期后自动无锁恢复为 `Healthy`。
    pub fn slot_health(&self, slot: &EngineSlot, now_secs: u64) -> SlotHealth {
        let target_key = slot.key();
        let Some(rec) = self
            .records
            .iter()
            .find(|r| slot_keys_match(&r.slot, &target_key))
        else {
            return SlotHealth::Healthy;
        };

        if rec.auth_blocked {
            return SlotHealth::AuthBlocked {
                reason: rec
                    .last_error
                    .clone()
                    .unwrap_or_else(|| "authentication failed".to_string()),
            };
        }

        if let Some(until) = rec.cooldown_until_epoch_secs {
            if until > now_secs {
                return SlotHealth::Cooldown {
                    until_epoch_secs: until,
                    reason: rec
                        .last_error
                        .clone()
                        .unwrap_or_else(|| "quota cooldown".to_string()),
                };
            }
        }

        SlotHealth::Healthy
    }

    /// 按原始候选顺序将槽位切分为 `(健康可用槽位, 受限槽位及原因)`。
    pub fn partition_slots(
        &self,
        candidates: &[EngineSlot],
        now_secs: u64,
    ) -> (Vec<EngineSlot>, Vec<(EngineSlot, SlotHealth)>) {
        let mut healthy = Vec::new();
        let mut unavailable = Vec::new();
        for slot in candidates {
            match self.slot_health(slot, now_secs) {
                SlotHealth::Healthy => healthy.push(slot.clone()),
                other => unavailable.push((slot.clone(), other)),
            }
        }
        (healthy, unavailable)
    }

    /// 过滤并返回本轮可尝试的槽位列表：
    /// - 存在 `Healthy` 槽位时按原顺序保留全部 `Healthy` 槽位；
    /// - 无 `Healthy` 槽位时回退到冷却最早到期的单个 `Cooldown` 槽位（排除 `AuthBlocked`）；
    /// - 全部候选均为 `AuthBlocked` 时原样返回 `candidates`，交由底层直接向用户暴露明确鉴权报错。
    pub fn filter_available_slots(
        &self,
        candidates: &[EngineSlot],
        now_secs: u64,
    ) -> Vec<EngineSlot> {
        if candidates.is_empty() {
            return Vec::new();
        }
        let (healthy, unavailable) = self.partition_slots(candidates, now_secs);
        if !healthy.is_empty() {
            return healthy;
        }

        let mut earliest_cooldown: Option<(u64, EngineSlot)> = None;
        for (slot, health) in unavailable {
            if let SlotHealth::Cooldown {
                until_epoch_secs, ..
            } = health
            {
                let should_take = match &earliest_cooldown {
                    None => true,
                    Some((best_until, _)) => until_epoch_secs < *best_until,
                };
                if should_take {
                    earliest_cooldown = Some((until_epoch_secs, slot));
                }
            }
        }

        if let Some((_, best_slot)) = earliest_cooldown {
            return vec![best_slot];
        }

        candidates.to_vec()
    }

    /// 记录单轮执行结果：更新槽位健康度/退避冷却，原子保存 `state.toml` 并追加 `usage.jsonl`。
    pub fn record_turn_outcome(
        &mut self,
        paths: &AperturePaths,
        entry: &UsageEntry,
        error_message: Option<&str>,
    ) -> Result<(), String> {
        let event_ts = if entry.timestamp_epoch_secs > 0 {
            entry.timestamp_epoch_secs
        } else {
            now_epoch_secs()
        };

        let rec = self.find_or_insert_record(&entry.slot, event_ts);
        rec.updated_at_epoch_secs = event_ts;

        match entry.status {
            TurnStatus::Completed => {
                rec.completed_turns = rec.completed_turns.saturating_add(1);
                rec.total_output_chars = rec
                    .total_output_chars
                    .saturating_add(entry.output_chars as u64);
                rec.consecutive_failures = 0;
                rec.cooldown_until_epoch_secs = None;
                rec.auth_blocked = false;
                rec.last_error = None;
            }
            TurnStatus::Aborted => {
                // 用户主动取消：绝不计入失败惩罚、绝不触发冷却或封禁。
            }
            TurnStatus::Failed | TurnStatus::TimedOut => {
                rec.failed_turns = rec.failed_turns.saturating_add(1);
                rec.consecutive_failures = rec.consecutive_failures.saturating_add(1);
                let reason = error_message
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| entry.status.as_str());
                rec.last_error = Some(reason.to_string());

                match classify_failure(reason) {
                    FailureKind::Auth => {
                        rec.auth_blocked = true;
                        rec.cooldown_until_epoch_secs = None;
                    }
                    FailureKind::Quota { retry_after_secs } => {
                        let cooldown_secs = retry_after_secs.unwrap_or_else(|| {
                            let shift = rec.consecutive_failures.saturating_sub(1).min(12);
                            QUOTA_BASE_COOLDOWN_SECS
                                .saturating_mul(1_u64 << shift)
                                .min(QUOTA_MAX_COOLDOWN_SECS)
                        });
                        rec.cooldown_until_epoch_secs =
                            Some(event_ts.saturating_add(cooldown_secs));
                    }
                    FailureKind::Transient => {
                        let cooldown_secs = TRANSIENT_STEP_COOLDOWN_SECS
                            .saturating_mul(u64::from(rec.consecutive_failures))
                            .min(TRANSIENT_MAX_COOLDOWN_SECS);
                        rec.cooldown_until_epoch_secs =
                            Some(event_ts.saturating_add(cooldown_secs));
                    }
                }
            }
        }

        self.save(paths)?;
        append_usage_entry(paths, entry)
    }

    /// 手动解除某个槽位的鉴权封禁或配额冷却；若实际清理了状态则保存并返回 `Ok(true)`。
    pub fn clear_slot_block(
        &mut self,
        paths: &AperturePaths,
        slot: &EngineSlot,
    ) -> Result<bool, String> {
        let target_key = slot.key();
        let Some(rec) = self
            .records
            .iter_mut()
            .find(|r| slot_keys_match(&r.slot, &target_key))
        else {
            return Ok(false);
        };

        let had_block = rec.auth_blocked
            || rec.cooldown_until_epoch_secs.is_some()
            || rec.consecutive_failures > 0
            || rec.last_error.is_some();
        if !had_block {
            return Ok(false);
        }

        rec.auth_blocked = false;
        rec.cooldown_until_epoch_secs = None;
        rec.consecutive_failures = 0;
        rec.last_error = None;
        rec.updated_at_epoch_secs = now_epoch_secs();
        self.save(paths)?;
        Ok(true)
    }

    /// 读取最近至多 `limit` 条用量记录（按时间从旧到新排列）；`usage.jsonl` 不存在时返回空列表。
    pub fn read_recent_usage(
        paths: &AperturePaths,
        limit: usize,
    ) -> Result<Vec<UsageEntry>, String> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let usage_file = economy_usage_file(paths);
        if !usage_file.is_file() {
            return Ok(Vec::new());
        }
        let raw = fs::read_to_string(&usage_file)
            .map_err(|e| format!("failed to read usage ledger {}: {e}", usage_file.display()))?;
        let mut entries = Vec::new();
        for (idx, line) in raw.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let item: UsageEntry = serde_json::from_str(trimmed).map_err(|e| {
                format!(
                    "invalid usage JSONL at {} line {}: {e}",
                    usage_file.display(),
                    idx + 1
                )
            })?;
            entries.push(item);
        }
        if entries.len() > limit {
            let drain_count = entries.len() - limit;
            entries.drain(0..drain_count);
        }
        Ok(entries)
    }

    fn find_or_insert_record(&mut self, raw_slot: &str, now_secs: u64) -> &mut SlotQuotaRecord {
        let canonical = canonical_slot_name(raw_slot);
        if let Some(pos) = self
            .records
            .iter()
            .position(|r| slot_keys_match(&r.slot, &canonical))
        {
            return &mut self.records[pos];
        }
        self.records
            .push(SlotQuotaRecord::new(canonical, now_secs));
        self.records.last_mut().expect("record was just pushed")
    }
}

fn canonical_slot_name(raw: &str) -> String {
    EngineSlot::parse(raw)
        .map(|s| s.key())
        .unwrap_or_else(|_| raw.trim().to_string())
}

fn slot_keys_match(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    match (EngineSlot::parse(a), EngineSlot::parse(b)) {
        (Ok(sa), Ok(sb)) => sa == sb,
        _ => false,
    }
}

fn append_usage_entry(paths: &AperturePaths, entry: &UsageEntry) -> Result<(), String> {
    let usage_file = economy_usage_file(paths);
    if let Some(parent) = usage_file.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create economy dir {}: {e}", parent.display()))?;
    }
    let json_line = serde_json::to_string(entry)
        .map_err(|e| format!("failed to serialize usage entry: {e}"))?;
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&usage_file)
        .map_err(|e| format!("failed to open usage ledger {}: {e}", usage_file.display()))?;
    writeln!(file, "{json_line}")
        .map_err(|e| format!("failed to append usage ledger {}: {e}", usage_file.display()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailureKind {
    Auth,
    Quota { retry_after_secs: Option<u64> },
    Transient,
}

fn classify_failure(error_message: &str) -> FailureKind {
    let lower = error_message.to_ascii_lowercase();

    let explicit_auth = contains_status_code(&lower, "401")
        || lower.contains("unauthorized")
        || lower.contains("unauthenticated")
        || lower.contains("invalid api key")
        || lower.contains("invalid_api_key")
        || lower.contains("authentication")
        || lower.contains("auth expired")
        || lower.contains("not logged in");
    if explicit_auth {
        return FailureKind::Auth;
    }

    let is_quota = contains_status_code(&lower, "429")
        || contains_status_code(&lower, "529")
        || lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("rate-limit")
        || lower.contains("quota")
        || lower.contains("usage limit")
        || lower.contains("usage_limit")
        || lower.contains("usagelimitexceeded")
        || lower.contains("too many requests")
        || lower.contains("exhausted")
        || lower.contains("overloaded");
    if is_quota {
        return FailureKind::Quota {
            retry_after_secs: parse_retry_after_secs(&lower),
        };
    }

    if contains_status_code(&lower, "403") {
        return FailureKind::Auth;
    }

    FailureKind::Transient
}

fn contains_status_code(lower: &str, code: &str) -> bool {
    let bytes = lower.as_bytes();
    let needle = code.as_bytes();
    let mut start = 0;
    while let Some(rel_pos) = lower[start..].find(code) {
        let pos = start + rel_pos;
        let end = pos + needle.len();
        let prev_is_digit = pos > 0 && bytes[pos - 1].is_ascii_digit();
        let next_is_digit = end < bytes.len() && bytes[end].is_ascii_digit();
        if !prev_is_digit && !next_is_digit {
            return true;
        }
        start = pos + 1;
    }
    false
}

fn parse_retry_after_secs(lower: &str) -> Option<u64> {
    for marker in ["retry-after", "retry_after", "retry after"] {
        let mut search_from = 0;
        while let Some(rel_idx) = lower[search_from..].find(marker) {
            let after_marker = search_from + rel_idx + marker.len();
            let rest = &lower.as_bytes()[after_marker..];
            let mut i = 0;
            while i < rest.len()
                && matches!(rest[i], b' ' | b'\t' | b':' | b'=' | b'"' | b'\'')
            {
                i += 1;
            }
            let digit_start = i;
            while i < rest.len() && rest[i].is_ascii_digit() {
                i += 1;
            }
            if i > digit_start {
                if let Ok(num_str) = std::str::from_utf8(&rest[digit_start..i]) {
                    if let Ok(secs) = num_str.parse::<u64>() {
                        if (1..=MAX_RETRY_AFTER_SECS).contains(&secs) {
                            return Some(secs);
                        }
                    }
                }
            }
            search_from = after_marker;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_auth_quota_retry_after_and_transient_errors() {
        assert_eq!(classify_failure("HTTP 401 Unauthorized"), FailureKind::Auth);
        assert_eq!(classify_failure("Error 403: Forbidden"), FailureKind::Auth);
        assert_eq!(classify_failure("Not logged in - run login"), FailureKind::Auth);
        assert_eq!(
            classify_failure("HTTP 429 Too Many Requests (Retry-After: 90)"),
            FailureKind::Quota {
                retry_after_secs: Some(90)
            }
        );
        assert_eq!(
            classify_failure("403 usageLimitExceeded for account"),
            FailureKind::Quota {
                retry_after_secs: None
            }
        );
        assert_eq!(
            classify_failure("529 API Overloaded"),
            FailureKind::Quota {
                retry_after_secs: None
            }
        );
        assert_eq!(
            classify_failure("request turn-1740199999 connection reset"),
            FailureKind::Transient
        );
    }
}
