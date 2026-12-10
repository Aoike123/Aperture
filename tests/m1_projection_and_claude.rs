//! M1 原生会话投影、Claude Code（`cc`）适配与 Agy 钩子降级专项集成测试：
//! 验证 `cc` 别名与号池隔离、跨引擎 `parentUuid` / `parentId` 原生多轮投影与往返增量追加，
//! 以及未安装 `agy-bridge` 时的透明安全降级（绝不伪造 `AGENTS.md`）。

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use aperture_core::engine::event::{AgentEvent, RunOptions, TurnStatus};
use aperture_core::projection::{ProjectionChannel, agy_bridge};
use aperture_core::engine::rotate::{RotationOptions, run_member_turn};
use aperture_core::engine::switcher::{
    EngineKind, EngineProfile, EngineSlot, RouteRequest, StaticSwitcher,
};
use aperture_core::infra::paths::{AperturePaths, normalize_path, strip_verbatim_prefix};
use aperture_core::infra::trace::{TraceEventKind, read_trace_events};
use aperture_core::session::{Session, WorkspaceMode, transcript};
use aperture_core::workspace::SharedWorkspace;
use aperture_core::workspace::worktree::AllocateOptions;
use serde::Deserialize;

static NEXT_SEQ: AtomicU64 = AtomicU64::new(1);
static PROJ_MOCK_BIN: OnceLock<PathBuf> = OnceLock::new();
const MOCK_CLI_SRC: &str = include_str!("fixtures/mock_cli.rs");

fn mock_cli_binary() -> &'static PathBuf {
    PROJ_MOCK_BIN.get_or_init(|| {
        let dir = std::env::temp_dir().join("aperture-m1-proj-mock");
        fs::create_dir_all(&dir).unwrap();
        let pid = std::process::id();
        let src = dir.join(format!("proj_mock_{pid}.rs"));
        let bin = dir.join(format!("proj_mock_{pid}{}", std::env::consts::EXE_SUFFIX));
        fs::write(&src, MOCK_CLI_SRC).unwrap();
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let output = Command::new(rustc).arg(&src).arg("-O").arg("-o").arg(&bin).output().unwrap();
        assert!(output.status.success(), "rustc failed: {}", String::from_utf8_lossy(&output.stderr));
        let _ = fs::remove_file(&src);
        bin
    })
}

#[derive(Debug, Deserialize)]
struct CapturedProjCall {
    mode: String,
    prompt: String,
    claude_config_dir: Option<String>,
    pi_session_content: Option<String>,
    claude_session_content: Option<String>,
    agy_hook_payload: Option<String>,
    args: Vec<String>,
}

struct ProjFixture {
    root: PathBuf,
    repo: PathBuf,
    capture_file: PathBuf,
    paths: AperturePaths,
}

impl ProjFixture {
    fn new(name: &str) -> Self {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let seq = NEXT_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = normalize_path(&std::env::temp_dir().join(format!("aperture-proj-{name}-{nanos}-{seq}")));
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
        fs::write(repo.join("README.md"), "# Projection Test\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "init"]);

        Self { root, repo, capture_file, paths: AperturePaths::from_root(home) }
    }

    fn cap_str(&self) -> String {
        strip_verbatim_prefix(&self.capture_file).to_string_lossy().into_owned()
    }

    fn read_captured(&self) -> Vec<CapturedProjCall> {
        let raw = fs::read_to_string(&self.capture_file).unwrap_or_default();
        raw.lines().filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str(l).unwrap()).collect()
    }
}

impl Drop for ProjFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn make_profile(engine: EngineKind, name: &str, bin: &PathBuf, cap: &str, extra: &[(&str, &str)], isolated: bool) -> EngineProfile {
    let mut env = BTreeMap::new();
    env.insert("MOCK_MODE".to_string(), engine.as_str().to_string());
    env.insert("MOCK_CAPTURE_FILE".to_string(), cap.to_string());
    for (k, v) in extra {
        env.insert((*k).to_string(), (*v).to_string());
    }
    EngineProfile {
        name: name.to_string(),
        engine,
        binary: Some(bin.clone()),
        model: None,
        isolated_home: isolated,
        extra_env: env,
    }
}

#[test]
fn claude_cc_alias_projects_native_jsonl_and_rotates_account_pool() {
    let fx = ProjFixture::new("cc-pool");
    let bin = mock_cli_binary();
    let cap = fx.cap_str();

    let switcher = StaticSwitcher::new(vec![
        make_profile(EngineKind::Pi, "default", bin, &cap, &[], false),
        make_profile(EngineKind::Claude, "acct-1", bin, &cap, &[("MOCK_FORCE_FAIL", "1")], true),
        make_profile(EngineKind::Claude, "acct-2", bin, &cap, &[], true),
    ]);
    let ws = SharedWorkspace::discover_or_load(&fx.paths, &fx.repo).unwrap();
    let mut session = Session::create(&fx.paths, &ws, Some("s-cc".into())).unwrap();
    session.add_member(&fx.paths, &ws, "main", WorkspaceMode::Inherit, AllocateOptions::default()).unwrap();

    // Turn 1: Pi 起步。
    run_member_turn(
        &fx.paths, &ws, &mut session, "main", &switcher,
        &RouteRequest { preferred_engine: Some(EngineKind::Pi), ..Default::default() },
        &RunOptions { prompt: "先定位接口入口".into(), ..Default::default() },
        &RotationOptions::default(), &mut |_| {},
    ).unwrap();

    // Turn 2: 通过 `cc:acct-1` 别名切往 Claude 号池；`acct-1` 额度耗尽自动轮换至 `claude:acct-2`，
    // 并向 `acct-2` 的独立 CLAUDE_CONFIG_DIR 投影合法的 `parentUuid` 原生会话 JSONL。
    let cc_slot = EngineSlot::parse("cc:acct-1").unwrap();
    assert_eq!(cc_slot, EngineSlot::new(EngineKind::Claude, "acct-1"));
    let mut events = Vec::new();
    let r2 = run_member_turn(
        &fx.paths, &ws, &mut session, "main", &switcher,
        &RouteRequest { preferred_engine: Some(cc_slot.engine), preferred_profile: Some(cc_slot.profile), ..Default::default() },
        &RunOptions { prompt: "接着补充单测".into(), ..Default::default() },
        &RotationOptions {
            fallback_slots: vec![EngineSlot::parse("cc:acct-2").unwrap()],
            auto_rotate: false,
            auto_context: true,
            trace_enabled: None,
            agy_bridge_override: None,
        },
        &mut |ev| events.push(ev.clone()),
    ).unwrap();

    assert_eq!(r2.attempts.len(), 2);
    assert_eq!(r2.result.status, TurnStatus::Completed);
    assert_eq!(r2.selected.target.profile_name, "acct-2");
    assert!(matches!(r2.projection_channel, ProjectionChannel::ClaudeNativeSession { turns_written: 1, .. }));
    assert!(events.iter().any(|e| matches!(e, AgentEvent::ToolStart { tool_name, .. } if tool_name == "Bash")));
    assert!(events.iter().any(|e| matches!(e, AgentEvent::ToolEnd { tool_name, is_error: false, .. } if tool_name == "Bash")));

    let calls = fx.read_captured();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[1].mode, "claude");
    assert_eq!(calls[2].mode, "claude");
    assert!(calls[1].claude_config_dir.as_deref().unwrap().ends_with("acct-1"));
    assert!(calls[2].claude_config_dir.as_deref().unwrap().ends_with("acct-2"));
    assert_eq!(calls[2].prompt, "接着补充单测");
    assert!(calls[2].args.windows(2).any(|w| w[0] == "--resume"));
    let cc_jsonl = calls[2].claude_session_content.as_deref().unwrap();
    assert!(cc_jsonl.contains("\"parentUuid\":null"));
    assert!(cc_jsonl.contains("先定位接口入口"));
    assert!(cc_jsonl.contains("Pi完成初版改动"));
}

#[test]
fn agy_bridge_fallback_when_uninstalled_never_forges_agents_md() {
    let fx = ProjFixture::new("agy-fallback");
    let bin = mock_cli_binary();
    let cap = fx.cap_str();

    // 额外在独立临时目录跑通一次桥接安装 / 一次性钩子消费 / 卸载生命周期。
    let plugin_dir = fx.root.join("plugins").join(agy_bridge::AGY_BRIDGE_PLUGIN_NAME);
    agy_bridge::install_bridge_plugin_at(&plugin_dir, bin).unwrap();
    assert!(agy_bridge::is_bridge_installed_in(&plugin_dir));
    assert!(agy_bridge::uninstall_bridge_plugin_at(&plugin_dir).unwrap());

    let switcher = StaticSwitcher::new(vec![
        make_profile(EngineKind::Pi, "default", bin, &cap, &[], false),
        make_profile(EngineKind::Agy, "default", bin, &cap, &[], false),
    ]);
    let ws = SharedWorkspace::discover_or_load(&fx.paths, &fx.repo).unwrap();
    let mut session = Session::create(&fx.paths, &ws, Some("s-agy-fb".into())).unwrap();
    session.add_member(&fx.paths, &ws, "main", WorkspaceMode::Inherit, AllocateOptions::default()).unwrap();

    run_member_turn(
        &fx.paths, &ws, &mut session, "main", &switcher,
        &RouteRequest { preferred_engine: Some(EngineKind::Pi), ..Default::default() },
        &RunOptions { prompt: "检查目录结构".into(), ..Default::default() },
        &RotationOptions::default(), &mut |_| {},
    ).unwrap();

    let agy_prompt = "按刚才检查结果总结";
    let r2 = run_member_turn(
        &fx.paths, &ws, &mut session, "main", &switcher,
        &RouteRequest { preferred_engine: Some(EngineKind::Agy), ..Default::default() },
        &RunOptions { prompt: agy_prompt.into(), ..Default::default() },
        &RotationOptions { agy_bridge_override: Some(false), ..Default::default() },
        &mut |_| {},
    ).unwrap();

    assert!(matches!(r2.projection_channel, ProjectionChannel::AgyPromptFallback { turns_summarized: 1, .. }));
    assert!(!fx.paths.session_native_engine_dir("s-agy-fb", "agy").join("context-main").exists());

    // `transcript.jsonl` 中保存的用户原话绝不掺入降级前情包裹标签。
    let tr = transcript::read_all_turns(&session.transcript_path(&fx.paths)).unwrap();
    assert_eq!(tr[1].user_prompt, agy_prompt);

    let trace_events = read_trace_events(&r2.trace_path.unwrap()).unwrap();
    assert!(trace_events.iter().any(|e| matches!(
        &e.kind,
        TraceEventKind::AssetInjected { channel, native_mechanism, .. }
            if channel == "checkpoint_fallback" && native_mechanism.contains("agy-bridge")
    )));

    let calls = fx.read_captured();
    assert_eq!(calls[1].agy_hook_payload, None);
    assert!(!calls[1].args.iter().any(|a| a.contains("context-main")));
    assert!(calls[1].prompt.contains("<prior_session_checkpoint>"));
    assert!(calls[1].prompt.contains(agy_prompt));
}

#[test]
fn pi_round_trip_appends_incrementally_to_existing_v3_jsonl() {
    let fx = ProjFixture::new("pi-append");
    let bin = mock_cli_binary();
    let cap = fx.cap_str();

    let switcher = StaticSwitcher::new(vec![
        make_profile(EngineKind::Pi, "default", bin, &cap, &[("MOCK_PI_WRITE_SESSION", "1")], false),
        make_profile(EngineKind::Claude, "default", bin, &cap, &[], true),
    ]);
    let ws = SharedWorkspace::discover_or_load(&fx.paths, &fx.repo).unwrap();
    let mut session = Session::create(&fx.paths, &ws, Some("s-pi-inc".into())).unwrap();
    session.add_member(&fx.paths, &ws, "main", WorkspaceMode::Inherit, AllocateOptions::default()).unwrap();

    // Turn 1: Pi 生成原生 v3 会话文件在 sessions/<id>/native/pi/。
    run_member_turn(
        &fx.paths, &ws, &mut session, "main", &switcher,
        &RouteRequest { preferred_engine: Some(EngineKind::Pi), ..Default::default() },
        &RunOptions { prompt: "第一轮在Pi完成".into(), ..Default::default() },
        &RotationOptions::default(), &mut |_| {},
    ).unwrap();

    // Turn 2: 切到 Claude 跑第 2 轮。
    run_member_turn(
        &fx.paths, &ws, &mut session, "main", &switcher,
        &RouteRequest { preferred_engine: Some(EngineKind::Claude), ..Default::default() },
        &RunOptions { prompt: "第二轮在Claude完成".into(), ..Default::default() },
        &RotationOptions::default(), &mut |_| {},
    ).unwrap();

    // Turn 3: 切回 Pi，应命中已有 v3 文件并以 `appended: true` 只追加缺失的第 2 轮。
    let r3 = run_member_turn(
        &fx.paths, &ws, &mut session, "main", &switcher,
        &RouteRequest { preferred_engine: Some(EngineKind::Pi), ..Default::default() },
        &RunOptions { prompt: "回到Pi增量续聊".into(), ..Default::default() },
        &RotationOptions::default(), &mut |_| {},
    ).unwrap();

    assert!(matches!(
        r3.projection_channel,
        ProjectionChannel::PiNativeSession { appended: true, turns_written: 1, .. }
    ));
    assert_eq!(r3.carried_turns, 1);

    let calls = fx.read_captured();
    let pi_raw = calls[2].pi_session_content.as_deref().unwrap();
    let lines: Vec<&str> = pi_raw.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(lines.len(), 5);
    assert!(pi_raw.contains("第一轮在Pi完成"));
    assert!(pi_raw.contains("第二轮在Claude完成"));
    assert!(pi_raw.contains("Claude已接棒完成"));
    assert!(pi_raw.contains(r#""parentId":"2222bbbb""#));
}
