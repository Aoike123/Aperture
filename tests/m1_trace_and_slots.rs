//! M1 号池槽位隔离与 DSH 风格轨迹看板集成测试：
//! 验证同引擎多账号轮换零串号、Aborted 不降级、全链路轨迹（注入身份 + 真实工具活动 + 密钥脱敏）、
//! 以及通过配置或参数零开销关闭轨迹日志。

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use aperture_core::engine::event::{RunOptions, TurnStatus};
use aperture_core::engine::rotate::{RotationOptions, run_member_turn};
use aperture_core::engine::switcher::{EngineKind, EngineProfile, EngineSlot, RouteRequest, StaticSwitcher};
use aperture_core::infra::paths::{AperturePaths, normalize_path, strip_verbatim_prefix};
use aperture_core::infra::trace::{TraceEventKind, format_trace_board, read_trace_events};
use aperture_core::session::{Session, WorkspaceMode, slot_binding_key};
use aperture_core::workspace::SharedWorkspace;
use aperture_core::workspace::worktree::AllocateOptions;
use serde::Deserialize;

static NEXT_SLOT_SEQ: AtomicU64 = AtomicU64::new(1);
static SLOT_MOCK_BIN: OnceLock<PathBuf> = OnceLock::new();
const MOCK_CLI_SRC: &str = include_str!("fixtures/mock_cli.rs");

fn mock_cli_binary() -> &'static PathBuf {
    SLOT_MOCK_BIN.get_or_init(|| {
        let dir = std::env::temp_dir().join("aperture-m1-slot-mock");
        fs::create_dir_all(&dir).unwrap();
        let pid = std::process::id();
        let src = dir.join(format!("slot_mock_{pid}.rs"));
        let bin = dir.join(format!("slot_mock_{pid}{}", std::env::consts::EXE_SUFFIX));
        fs::write(&src, MOCK_CLI_SRC).unwrap();
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let output = Command::new(rustc).arg(&src).arg("-O").arg("-o").arg(&bin).output().unwrap();
        assert!(output.status.success(), "rustc failed: {}", String::from_utf8_lossy(&output.stderr));
        let _ = fs::remove_file(&src);
        bin
    })
}

#[derive(Debug, Deserialize)]
struct CapturedSlotCall {
    mode: String,
    prompt: String,
    codex_home: Option<String>,
    args: Vec<String>,
}

struct SlotTraceFixture {
    root: PathBuf,
    repo: PathBuf,
    capture_file: PathBuf,
    paths: AperturePaths,
}

impl SlotTraceFixture {
    fn new(name: &str) -> Self {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let seq = NEXT_SLOT_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = normalize_path(&std::env::temp_dir().join(format!("aperture-slot-{name}-{nanos}-{seq}")));
        let repo = root.join("repo");
        let home = root.join("aperture-home");
        let capture_file = root.join("captured.jsonl");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&home).unwrap();

        let git = |args: &[&str]| {
            let o = Command::new("git").arg("-C").arg(&repo).args(args).output().unwrap();
            assert!(o.status.success(), "git {:?} failed", args);
        };
        git(&["init"]);
        git(&["config", "user.name", "Aperture Test"]);
        git(&["config", "user.email", "test@aperture.local"]);
        fs::write(repo.join("README.md"), "# Slot & Trace Test\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "init"]);

        Self {
            root,
            repo,
            capture_file,
            paths: AperturePaths::from_root(home),
        }
    }

    fn read_captured(&self) -> Vec<CapturedSlotCall> {
        let raw = fs::read_to_string(&self.capture_file).unwrap_or_default();
        raw.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

impl Drop for SlotTraceFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn same_engine_account_pool_rotates_cleanly_and_records_dsh_trace_board() {
    let fx = SlotTraceFixture::new("pool-trace");
    let bin = mock_cli_binary().clone();
    let cap_str = strip_verbatim_prefix(&fx.capture_file).to_string_lossy().into_owned();

    let mut env1 = BTreeMap::new();
    env1.insert("MOCK_MODE".into(), "codex".into());
    env1.insert("MOCK_CAPTURE_FILE".into(), cap_str.clone());
    env1.insert("MOCK_FORCE_FAIL".into(), "1".into());
    env1.insert("OPENAI_API_KEY".into(), "sk-top-secret-999".into());

    let mut env2 = BTreeMap::new();
    env2.insert("MOCK_MODE".into(), "codex".into());
    env2.insert("MOCK_CAPTURE_FILE".into(), cap_str);
    env2.insert("OPENAI_API_KEY".into(), "sk-acct2-secret".into());

    let mut abort_env = BTreeMap::new();
    abort_env.insert("MOCK_MODE".into(), "pi".into());
    abort_env.insert("MOCK_FORCE_FAIL".into(), "abort".into());

    let switcher = StaticSwitcher::new(vec![
        EngineProfile {
            name: "acct-1".into(), engine: EngineKind::Codex, binary: Some(bin.clone()),
            model: Some("o3".into()), isolated_home: true, extra_env: env1,
        },
        EngineProfile {
            name: "acct-2".into(), engine: EngineKind::Codex, binary: Some(bin.clone()),
            model: None, isolated_home: true, extra_env: env2,
        },
        EngineProfile {
            name: "default".into(), engine: EngineKind::Pi, binary: Some(bin),
            model: None, isolated_home: false, extra_env: abort_env,
        },
    ]);

    let ws = SharedWorkspace::discover_or_load(&fx.paths, &fx.repo).unwrap();
    let mut session = Session::create(&fx.paths, &ws, Some("s-pool".into())).unwrap();
    session.add_member(&fx.paths, &ws, "main", WorkspaceMode::Inherit, AllocateOptions::default()).unwrap();

    // 同引擎从 codex:acct-1 降级切往 codex:acct-2：保留模型参数、彻底隔离 CODEX_HOME、绝不串用 native_session_id。
    let rot = run_member_turn(
        &fx.paths, &ws, &mut session, "main", &switcher,
        &RouteRequest {
            preferred_engine: Some(EngineKind::Codex),
            preferred_profile: Some("acct-1".into()),
            model_override: Some("gpt-5".into()),
            ..Default::default()
        },
        &RunOptions { prompt: "跑一次同引擎号池轮换".into(), model_override: Some("gpt-5".into()), ..Default::default() },
        &RotationOptions {
            fallback_slots: vec![EngineSlot::new(EngineKind::Codex, "acct-2")],
            auto_rotate: false,
            auto_context: true,
            trace_enabled: None,
            agy_bridge_override: None,
        },
        &mut |_| {},
    ).unwrap();

    assert_eq!(rot.attempts.len(), 2);
    assert_eq!(rot.attempts[0].slot, EngineSlot::new(EngineKind::Codex, "acct-1"));
    assert_eq!(rot.attempts[1].slot, EngineSlot::new(EngineKind::Codex, "acct-2"));
    assert_eq!(rot.result.status, TurnStatus::Completed);
    assert_eq!(rot.selected.target.profile_name, "acct-2");
    assert_eq!(rot.selected.native_session_id, None);
    assert_eq!(rot.result.native_session_id.as_deref(), Some("codex-thr-acct-2"));

    let reloaded = Session::load(&fx.paths, "s-pool").unwrap();
    let member = reloaded.member("main").unwrap();
    assert_eq!(member.native_session_for("codex", "acct-2"), Some("codex-thr-acct-2"));
    assert_eq!(member.native_session_for("codex", "acct-1"), None);
    assert!(member.engine_bindings.contains_key(&slot_binding_key("codex", "acct-2")));

    let calls = fx.read_captured();
    assert_eq!(calls.len(), 2);
    assert!(calls[0].codex_home.as_deref().unwrap().ends_with("acct-1"));
    assert!(calls[1].codex_home.as_deref().unwrap().ends_with("acct-2"));
    assert_eq!(calls[1].prompt, "跑一次同引擎号池轮换");
    assert!(calls[1].args.windows(2).any(|w| w == ["--model", "gpt-5"]));

    // 校验 DSH 风格轨迹看板记录了全部注入身份、工具活动与密钥脱敏。
    let trace_path = rot.trace_path.expect("trace should be enabled by default");
    let events = read_trace_events(&trace_path).unwrap();
    assert!(events.iter().any(|e| matches!(&e.kind, TraceEventKind::RouteSelected { .. })));
    assert!(events.iter().any(|e| matches!(
        &e.kind,
        TraceEventKind::AssetInjected { channel, preview, .. }
            if channel == "account_env" && preview.contains("OPENAI_API_KEY=<redacted>") && !preview.contains("sk-top-secret-999")
    )));
    assert!(events.iter().any(|e| matches!(
        &e.kind,
        TraceEventKind::AssetInjected { channel, native_mechanism, .. }
            if channel == "user_prompt" && native_mechanism == "stdin (-)"
    )));
    assert!(events.iter().any(|e| matches!(
        &e.kind,
        TraceEventKind::FallbackTriggered { from_slot, to_slot, .. }
            if from_slot == "codex:acct-1" && to_slot == "codex:acct-2"
    )));
    assert!(events.iter().any(|e| matches!(
        &e.kind,
        TraceEventKind::ToolActivity { phase, tool_name, .. }
            if phase == "end" && tool_name == "command_execution"
    )));
    assert!(events.iter().any(|e| matches!(&e.kind, TraceEventKind::SessionBound { native_session_id } if native_session_id == "codex-thr-acct-2")));
    assert!(events.iter().any(|e| matches!(&e.kind, TraceEventKind::TurnFinished { status: TurnStatus::Completed, .. })));

    let board = format_trace_board(&events, None, None);
    assert!(board.contains("[codex:acct-1]"));
    assert!(board.contains("[codex:acct-2]"));
    assert!(board.contains("cargo check"));

    // 人工中止/Aborted 绝不触发备选槽位降级。
    let abort_rot = run_member_turn(
        &fx.paths, &ws, &mut session, "main", &switcher,
        &RouteRequest { preferred_engine: Some(EngineKind::Pi), ..Default::default() },
        &RunOptions { prompt: "人工中断".into(), ..Default::default() },
        &RotationOptions {
            fallback_slots: vec![EngineSlot::new(EngineKind::Codex, "acct-2")],
            ..Default::default()
        },
        &mut |_| {},
    ).unwrap();
    assert_eq!(abort_rot.attempts.len(), 1);
    assert_eq!(abort_rot.result.status, TurnStatus::Aborted);
}

#[test]
fn trace_can_be_disabled_via_config_toml_or_flag_with_zero_disk_io() {
    let fx = SlotTraceFixture::new("trace-off");
    let bin = mock_cli_binary();
    let cfg_text = format!(
        r#"
default_order = ["agy", "codex:acct-2", "pi"]

[trace]
enabled = false

[[profiles]]
name = "default"
engine = "agy"
binary = "{}"
model = "custom-agy-model"
[profiles.extra_env]
MOCK_MODE = "agy"
MOCK_CAPTURE_FILE = "{}"
"#,
        strip_verbatim_prefix(bin).to_string_lossy().replace('\\', "\\\\"),
        strip_verbatim_prefix(&fx.capture_file).to_string_lossy().replace('\\', "\\\\"),
    );
    fs::write(fx.paths.config_file(), cfg_text).unwrap();

    let switcher = StaticSwitcher::load_or_default(&fx.paths).unwrap();
    assert!(!switcher.trace_enabled());

    let ws = SharedWorkspace::discover_or_load(&fx.paths, &fx.repo).unwrap();
    let mut session = Session::create(&fx.paths, &ws, Some("s-off".into())).unwrap();
    session.add_member(&fx.paths, &ws, "main", WorkspaceMode::Inherit, AllocateOptions::default()).unwrap();

    let rot = run_member_turn(
        &fx.paths, &ws, &mut session, "main", &switcher,
        &RouteRequest::default(),
        &RunOptions { prompt: "按配置顺序零轨迹执行".into(), ..Default::default() },
        &RotationOptions {
            auto_rotate: true,
            trace_enabled: None,
            agy_bridge_override: None,
            ..Default::default()
        },
        &mut |_| {},
    ).unwrap();

    assert_eq!(rot.selected.target.engine, EngineKind::Agy);
    assert_eq!(rot.result.status, TurnStatus::Completed);
    assert_eq!(rot.trace_path, None);
    assert!(!session.trace_path(&fx.paths).exists());
    assert!(!session.board_path(&fx.paths).exists());

    let calls = fx.read_captured();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].mode, "agy");
    assert!(calls[0].args.windows(2).any(|w| w == ["--model", "custom-agy-model"]));
}
