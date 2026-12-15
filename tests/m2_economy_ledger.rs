//! M2 算力经济配额账本与无笼脏写重放护栏集成测试：
//! 验证懒创建、429 指数退避与 Retry-After 冷却过滤、到期自动恢复、401 鉴权封禁与手动解封、
//! `TurnStatus::Aborted` 零惩罚、`usage.jsonl` 流水读写闭环，以及真实 Git 仓库追踪/未跟踪改动指纹检测。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use aperture_core::economy::{
    EconomyLedger, SlotHealth, UsageEntry, capture_worktree_fingerprint, has_dirty_mutation,
};
use aperture_core::engine::event::TurnStatus;
use aperture_core::engine::switcher::EngineSlot;
use aperture_core::infra::paths::{AperturePaths, normalize_path};
use aperture_core::infra::process::headless_command;

static NEXT_ECON_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempEconomyFixture {
    root: PathBuf,
    repo: PathBuf,
    non_git: PathBuf,
    paths: AperturePaths,
}

impl TempEconomyFixture {
    fn new(name: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = NEXT_ECON_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = normalize_path(
            &std::env::temp_dir().join(format!("aperture-m2-econ-{name}-{nanos}-{seq}")),
        );
        let repo = root.join("repo");
        let non_git = root.join("plain-dir");
        let home = root.join("aperture-home");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&non_git).unwrap();
        fs::create_dir_all(&home).unwrap();
        Self {
            root,
            repo,
            non_git,
            paths: AperturePaths::from_root(home),
        }
    }

    fn init_git_repo(&self) {
        run_git(&self.repo, &["init"]);
        run_git(&self.repo, &["config", "user.name", "Aperture Test"]);
        run_git(&self.repo, &["config", "user.email", "test@aperture.local"]);
    }
}

impl Drop for TempEconomyFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn run_git(dir: &Path, args: &[&str]) {
    let out = headless_command("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("git should run");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn sample_usage(ts: u64, turn_id: &str, slot: &str, status: TurnStatus, out_chars: usize) -> UsageEntry {
    UsageEntry {
        timestamp_epoch_secs: ts,
        session_id: "sess-econ".to_string(),
        member: "main".to_string(),
        turn_id: turn_id.to_string(),
        slot: slot.to_string(),
        status,
        duration_ms: 420,
        prompt_chars: 32,
        output_chars: out_chars,
        thinking_chars: 16,
    }
}

#[test]
fn economy_files_remain_lazy_before_first_turn() {
    let fx = TempEconomyFixture::new("lazy");
    let econ_dir = fx.paths.root().join("economy");

    let mut ledger = EconomyLedger::load(&fx.paths).unwrap();
    assert!(ledger.records().is_empty());
    assert!(EconomyLedger::read_recent_usage(&fx.paths, 50).unwrap().is_empty());
    assert!(
        !ledger
            .clear_slot_block(&fx.paths, &EngineSlot::parse("codex:acct-1").unwrap())
            .unwrap()
    );

    assert!(!econ_dir.exists(), "economy dir must not exist before first turn");
    assert!(!econ_dir.join("state.toml").exists());
    assert!(!econ_dir.join("usage.jsonl").exists());
}

#[test]
fn quota_429_cooldown_filtering_backoff_and_time_expiry_auto_recovery() {
    let fx = TempEconomyFixture::new("quota-429");
    let c1 = EngineSlot::parse("codex:acct-1").unwrap();
    let c2 = EngineSlot::parse("codex:acct-2").unwrap();
    let agy = EngineSlot::parse("agy:default").unwrap();

    let mut ledger = EconomyLedger::load(&fx.paths).unwrap();

    // 第 1 次 429：默认 300s 退避冷却（1000 -> 1300）。
    let e1 = sample_usage(1_000, "t-1", &c1.key(), TurnStatus::Failed, 0);
    ledger
        .record_turn_outcome(
            &fx.paths,
            &e1,
            Some("HTTP 429 Too Many Requests: quota limit reached"),
        )
        .unwrap();

    let mut reloaded = EconomyLedger::load(&fx.paths).unwrap();
    assert_eq!(
        reloaded.slot_health(&c1, 1_100),
        SlotHealth::Cooldown {
            until_epoch_secs: 1_300,
            reason: "HTTP 429 Too Many Requests: quota limit reached".to_string(),
        }
    );

    let (healthy, blocked) = reloaded.partition_slots(&[c1.clone(), c2.clone(), agy.clone()], 1_100);
    assert_eq!(healthy, vec![c2.clone(), agy.clone()]);
    assert_eq!(blocked.len(), 1);
    assert_eq!(blocked[0].0, c1);

    assert_eq!(
        reloaded.filter_available_slots(&[c1.clone(), c2.clone(), agy.clone()], 1_100),
        vec![c2.clone(), agy.clone()]
    );

    // 第 2 次连续 429：指数退避 600s（1100 -> 1700）；同时 c2 触发带 Retry-After: 90 的 429（1100 -> 1190）。
    let e2 = sample_usage(1_100, "t-2", &c1.key(), TurnStatus::Failed, 0);
    reloaded
        .record_turn_outcome(&fx.paths, &e2, Some("rate_limit_error: overloaded"))
        .unwrap();
    let e3 = sample_usage(1_100, "t-3", &c2.key(), TurnStatus::Failed, 0);
    reloaded
        .record_turn_outcome(&fx.paths, &e3, Some("429 Too Many Requests; Retry-After: 90"))
        .unwrap();

    // 当全部非封禁候选都处于 Cooldown 时，回退到最早到期（1190 < 1700）的 c2。
    assert_eq!(
        reloaded.filter_available_slots(&[c1.clone(), c2.clone()], 1_150),
        vec![c2.clone()]
    );

    // 时间推进到 >= until_epoch_secs 后自动恢复 Healthy，无需人工干预。
    assert_eq!(reloaded.slot_health(&c2, 1_190), SlotHealth::Healthy);
    assert!(matches!(
        reloaded.slot_health(&c1, 1_699),
        SlotHealth::Cooldown { until_epoch_secs: 1_700, .. }
    ));
    assert_eq!(reloaded.slot_health(&c1, 1_700), SlotHealth::Healthy);
    assert_eq!(
        reloaded.filter_available_slots(&[c1.clone(), c2.clone()], 1_700),
        vec![c1.clone(), c2.clone()]
    );

    // 正常完成后重置连续失败计数与错误记录，并累加输出字符数。
    let e4 = sample_usage(1_710, "t-4", &c1.key(), TurnStatus::Completed, 512);
    reloaded.record_turn_outcome(&fx.paths, &e4, None).unwrap();
    let rec_c1 = reloaded.records().iter().find(|r| r.slot == c1.key()).unwrap();
    assert_eq!(rec_c1.consecutive_failures, 0);
    assert_eq!(rec_c1.cooldown_until_epoch_secs, None);
    assert_eq!(rec_c1.last_error, None);
    assert_eq!(rec_c1.completed_turns, 1);
    assert_eq!(rec_c1.failed_turns, 2);
    assert_eq!(rec_c1.total_output_chars, 512);
}

#[test]
fn auth_401_block_excludes_slot_until_clear_slot_block() {
    let fx = TempEconomyFixture::new("auth-401");
    let claude = EngineSlot::parse("claude:acct-1").unwrap();
    let codex = EngineSlot::parse("codex:acct-1").unwrap();

    let mut ledger = EconomyLedger::load(&fx.paths).unwrap();
    ledger
        .record_turn_outcome(
            &fx.paths,
            &sample_usage(2_000, "t-auth", &claude.key(), TurnStatus::Failed, 0),
            Some("HTTP 401 Unauthorized: Invalid API key"),
        )
        .unwrap();
    ledger
        .record_turn_outcome(
            &fx.paths,
            &sample_usage(2_000, "t-timeout", &codex.key(), TurnStatus::TimedOut, 0),
            Some("process tree timed out after 30s"),
        )
        .unwrap();

    // 鉴权失败不会随时间流逝自动解封。
    assert_eq!(
        ledger.slot_health(&claude, 99_999),
        SlotHealth::AuthBlocked {
            reason: "HTTP 401 Unauthorized: Invalid API key".to_string(),
        }
    );
    let health_json = serde_json::to_value(ledger.slot_health(&claude, 99_999)).unwrap();
    assert_eq!(health_json["state"], "auth_blocked");

    // 存在 Cooldown 槽位时仍严格排除 AuthBlocked 槽位；仅当所有候选均为 AuthBlocked 时才原样返回暴露报错。
    assert_eq!(
        ledger.filter_available_slots(&[claude.clone(), codex.clone()], 2_010),
        vec![codex.clone()]
    );
    assert_eq!(
        ledger.filter_available_slots(&[claude.clone()], 2_010),
        vec![claude.clone()]
    );

    assert!(ledger.clear_slot_block(&fx.paths, &claude).unwrap());
    assert!(!ledger.clear_slot_block(&fx.paths, &claude).unwrap());

    let reloaded = EconomyLedger::load(&fx.paths).unwrap();
    assert_eq!(reloaded.slot_health(&claude, 2_010), SlotHealth::Healthy);
    assert_eq!(
        reloaded.filter_available_slots(&[claude.clone(), codex.clone()], 2_010),
        vec![claude]
    );
}

#[test]
fn aborted_turn_does_not_penalize_and_usage_jsonl_round_trips() {
    let fx = TempEconomyFixture::new("aborted-usage");
    let pi = EngineSlot::parse("pi:default").unwrap();
    let mut ledger = EconomyLedger::load(&fx.paths).unwrap();

    let u1 = sample_usage(3_000, "turn-1", &pi.key(), TurnStatus::Completed, 120);
    let u2 = sample_usage(3_010, "turn-2", &pi.key(), TurnStatus::Aborted, 15);
    let u3 = sample_usage(3_020, "turn-3", &pi.key(), TurnStatus::Completed, 280);

    ledger.record_turn_outcome(&fx.paths, &u1, None).unwrap();
    ledger
        .record_turn_outcome(&fx.paths, &u2, Some("cancelled by user"))
        .unwrap();
    assert_eq!(ledger.slot_health(&pi, 3_011), SlotHealth::Healthy);
    let rec_after_abort = ledger.records().iter().find(|r| r.slot == pi.key()).unwrap();
    assert_eq!(rec_after_abort.failed_turns, 0);
    assert_eq!(rec_after_abort.consecutive_failures, 0);
    assert_eq!(rec_after_abort.cooldown_until_epoch_secs, None);
    assert!(!rec_after_abort.auth_blocked);

    ledger.record_turn_outcome(&fx.paths, &u3, None).unwrap();

    let all_usage = EconomyLedger::read_recent_usage(&fx.paths, 10).unwrap();
    assert_eq!(all_usage, vec![u1, u2.clone(), u3.clone()]);

    let tail_two = EconomyLedger::read_recent_usage(&fx.paths, 2).unwrap();
    assert_eq!(tail_two, vec![u2, u3]);
}

#[test]
fn worktree_fingerprint_detects_tracked_edits_and_untracked_files() {
    let fx = TempEconomyFixture::new("fingerprint");

    // 非 Git 目录必须安全返回 None / false。
    assert_eq!(capture_worktree_fingerprint(&fx.non_git), None);
    assert!(!has_dirty_mutation(None, &fx.non_git));

    fx.init_git_repo();
    fs::create_dir_all(fx.repo.join("src")).unwrap();
    fs::write(fx.repo.join("README.md"), "# Fingerprint Test\n").unwrap();
    fs::write(fx.repo.join("src/lib.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();
    run_git(&fx.repo, &["add", "."]);
    run_git(&fx.repo, &["commit", "-m", "initial"]);

    let fp_clean = capture_worktree_fingerprint(&fx.repo).expect("valid git repo should fingerprint");
    assert_eq!(fp_clean.as_str().len(), 16);
    assert_eq!(capture_worktree_fingerprint(&fx.repo).as_ref(), Some(&fp_clean));
    assert!(!has_dirty_mutation(Some(&fp_clean), &fx.repo));
    assert!(!has_dirty_mutation(None, &fx.repo));
    assert!(!has_dirty_mutation(Some(&fp_clean), &fx.non_git));

    // 1. 修改已追踪文件 -> 触发脏改动判定；还原后指纹恢复一致。
    fs::write(fx.repo.join("src/lib.rs"), "pub fn answer() -> u32 { 99 }\n").unwrap();
    assert!(has_dirty_mutation(Some(&fp_clean), &fx.repo));

    fs::write(fx.repo.join("src/lib.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();
    assert!(!has_dirty_mutation(Some(&fp_clean), &fx.repo));

    // 2. 新增未追踪文件 -> 触发脏改动判定；同长度覆写未追踪文件同样能精确检出。
    let untracked = fx.repo.join("src/scratch_note.rs");
    fs::write(&untracked, "pub const TAG: &str = \"v1\";\n").unwrap();
    assert!(has_dirty_mutation(Some(&fp_clean), &fx.repo));

    let fp_with_untracked = capture_worktree_fingerprint(&fx.repo).unwrap();
    assert!(!has_dirty_mutation(Some(&fp_with_untracked), &fx.repo));

    fs::write(&untracked, "pub const TAG: &str = \"v2\";\n").unwrap();
    assert!(has_dirty_mutation(Some(&fp_with_untracked), &fx.repo));
}
