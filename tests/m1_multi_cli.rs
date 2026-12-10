//! M1 原生通道与干净上下文映射测试：
//! 验证 Codex/Agy 流式协议、跨槽位切换保持 `user_prompt` 100% 纯净、原生指令/规则/Skill 通道投递、
//! `transcript.jsonl` 增量同步，以及彻底不创建或暴露 `board.jsonl`。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use aperture_core::engine::agy::run_agy_turn;
use aperture_core::engine::codex::run_codex_turn;
use aperture_core::engine::event::{AgentEvent, RunOptions, TurnStatus};
use aperture_core::engine::launch::prepare_launch;
use aperture_core::projection::ProjectionChannel;
use aperture_core::engine::rotate::{RotationOptions, run_member_turn};
use aperture_core::engine::switcher::{EngineKind, EngineProfile, RouteRequest, StaticSwitcher};
use aperture_core::infra::paths::{AperturePaths, normalize_path, strip_verbatim_prefix};
use aperture_core::session::{Session, WorkspaceMode, transcript};
use aperture_core::workspace::SharedWorkspace;
use aperture_core::workspace::worktree::AllocateOptions;
use serde::Deserialize;

static NEXT_TEST_SEQ: AtomicU64 = AtomicU64::new(1);
static MOCK_CLI_BIN: OnceLock<PathBuf> = OnceLock::new();
const MOCK_CLI_SRC: &str = include_str!("fixtures/mock_cli.rs");

fn mock_cli_binary() -> &'static PathBuf {
    MOCK_CLI_BIN.get_or_init(|| {
        let dir = std::env::temp_dir().join("aperture-m1-mock-bin");
        fs::create_dir_all(&dir).unwrap();
        let pid = std::process::id();
        let src = dir.join(format!("mock_cli_{pid}.rs"));
        let bin = dir.join(format!("mock_cli_{pid}{}", std::env::consts::EXE_SUFFIX));
        fs::write(&src, MOCK_CLI_SRC).unwrap();

        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let output = Command::new(rustc)
            .arg(&src)
            .arg("-O")
            .arg("-o")
            .arg(&bin)
            .output()
            .expect("rustc should compile mock CLI binary");
        assert!(
            output.status.success(),
            "failed to compile mock CLI: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let _ = fs::remove_file(&src);
        bin
    })
}

#[derive(Debug, Deserialize)]
struct CapturedCall {
    mode: String,
    cwd: String,
    prompt: String,
    system_context: Option<String>,
    skills: Vec<String>,
    pi_session_content: Option<String>,
    codex_rollout_content: Option<String>,
    agy_hook_payload: Option<String>,
    has_board_env: bool,
    args: Vec<String>,
}

struct CleanAssetFixture {
    root: PathBuf,
    repo: PathBuf,
    extra_dir: PathBuf,
    capture_file: PathBuf,
    paths: AperturePaths,
}

impl CleanAssetFixture {
    fn new(name: &str) -> Self {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let seq = NEXT_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = normalize_path(&std::env::temp_dir().join(format!("aperture-m1-{name}-{nanos}-{seq}")));
        let repo = root.join("repo");
        let extra_dir = root.join("shared-lib");
        let home = root.join("aperture-home");
        let capture_file = root.join("captured_calls.jsonl");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&extra_dir).unwrap();
        fs::create_dir_all(&home).unwrap();

        run_git(&repo, &["init"]);
        run_git(&repo, &["config", "user.name", "Aperture Test"]);
        run_git(&repo, &["config", "user.email", "test@aperture.local"]);
        fs::write(repo.join("README.md"), "# Clean Native Test\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "init"]);

        Self {
            root,
            repo,
            extra_dir,
            capture_file,
            paths: AperturePaths::from_root(home),
        }
    }

    fn read_captured(&self) -> Vec<CapturedCall> {
        let raw = fs::read_to_string(&self.capture_file).unwrap_or_default();
        raw.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn build_switcher(&self, isolated_codex: bool) -> StaticSwitcher {
        let bin = mock_cli_binary().clone();
        let make = |engine: EngineKind| {
            let mut env = std::collections::BTreeMap::new();
            env.insert("MOCK_MODE".to_string(), engine.as_str().to_string());
            env.insert(
                "MOCK_CAPTURE_FILE".to_string(),
                strip_verbatim_prefix(&self.capture_file).to_string_lossy().into_owned(),
            );
            EngineProfile {
                name: "default".to_string(),
                engine,
                binary: Some(bin.clone()),
                model: None,
                isolated_home: isolated_codex && matches!(engine, EngineKind::Codex | EngineKind::Claude),
                extra_env: env,
            }
        };
        StaticSwitcher::new(vec![
            make(EngineKind::Pi),
            make(EngineKind::Codex),
            make(EngineKind::Agy),
            make(EngineKind::Claude),
        ])
    }
}

impl Drop for CleanAssetFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn run_git(dir: &Path, args: &[&str]) {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
    assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
}

#[test]
fn codex_adapter_streams_jsonl_passes_add_dir_and_resumes() {
    let fx = CleanAssetFixture::new("codex-stream");
    let mut ws = SharedWorkspace::discover_or_load(&fx.paths, &fx.repo).unwrap();
    ws.add_extra_dir(&fx.extra_dir).unwrap();
    ws.save(&fx.paths).unwrap();

    let switcher = fx.build_switcher(false);
    let mut session = Session::create(&fx.paths, &ws, Some("s-codex".into())).unwrap();
    session.add_member(&fx.paths, &ws, "main", WorkspaceMode::Share, AllocateOptions::default()).unwrap();

    let ctx1 = prepare_launch(&fx.paths, &ws, &session, "main", &switcher, &RouteRequest {
        preferred_engine: Some(EngineKind::Codex), ..Default::default()
    }).unwrap();
    let mut events = Vec::new();
    let res1 = run_codex_turn(&ctx1, &RunOptions {
        prompt: "第一行中文\n第二行 & --flag".into(), ..Default::default()
    }, &mut |ev| events.push(ev.clone())).unwrap();

    assert_eq!(res1.status, TurnStatus::Completed);
    assert_eq!(res1.native_session_id.as_deref(), Some("codex-thr-202"));
    assert_eq!(res1.final_text, "Codex已复核修改");
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Warning { message } if message.contains("Under-development"))));
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Retry { attempt: 1, .. })));
    assert!(events.iter().any(|e| matches!(e, AgentEvent::ToolEnd { tool_name, .. } if tool_name == "command_execution")));

    session.record_engine_run(&fx.paths, "main", "codex", "default", res1.native_session_id.as_deref()).unwrap();
    let ctx2 = prepare_launch(&fx.paths, &ws, &session, "main", &switcher, &RouteRequest::default()).unwrap();
    let res2 = run_codex_turn(&ctx2, &RunOptions { prompt: "继续核查".into(), ..Default::default() }, &mut |_| {}).unwrap();
    assert_eq!(res2.status, TurnStatus::Completed);

    let calls = fx.read_captured();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].prompt, "第一行中文\n第二行 & --flag");
    assert!(!calls[0].has_board_env);
    assert!(calls[0].args.windows(2).any(|w| w[0] == "--add-dir" && Path::new(&w[1]) == fx.extra_dir));
    assert!(calls[1].args.windows(2).any(|w| w == ["resume", "codex-thr-202"]));

    session.remove_member(&fx.paths, "main", true).unwrap();
}

#[test]
fn agy_adapter_streams_ndjson_handles_leading_dash_and_resumes() {
    let fx = CleanAssetFixture::new("agy-stream");
    let mut ws = SharedWorkspace::discover_or_load(&fx.paths, &fx.repo).unwrap();
    ws.add_extra_dir(&fx.extra_dir).unwrap();
    ws.save(&fx.paths).unwrap();

    let switcher = fx.build_switcher(false);
    let mut session = Session::create(&fx.paths, &ws, Some("s-agy".into())).unwrap();
    session.add_member(&fx.paths, &ws, "main", WorkspaceMode::Inherit, AllocateOptions::default()).unwrap();

    let ctx1 = prepare_launch(&fx.paths, &ws, &session, "main", &switcher, &RouteRequest {
        preferred_engine: Some(EngineKind::Agy), ..Default::default()
    }).unwrap();
    let res1 = run_agy_turn(&ctx1, &RunOptions {
        prompt: "--leading-dash 中文提示词\n第二行".into(), ..Default::default()
    }, &mut |_| {}).unwrap();
    assert_eq!(res1.status, TurnStatus::Completed);
    assert_eq!(res1.native_session_id.as_deref(), Some("agy-conv-303"));

    session.record_engine_run(&fx.paths, "main", "agy", "default", res1.native_session_id.as_deref()).unwrap();
    let ctx2 = prepare_launch(&fx.paths, &ws, &session, "main", &switcher, &RouteRequest::default()).unwrap();
    let err_res = run_agy_turn(&ctx2, &RunOptions {
        prompt: "trigger-agy-error".into(), ..Default::default()
    }, &mut |_| {}).unwrap();
    assert_eq!(err_res.status, TurnStatus::Failed);
    assert_eq!(err_res.error_message.as_deref(), Some("agy model rejected"));

    let calls = fx.read_captured();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].prompt, "--leading-dash 中文提示词\n第二行");
    assert_eq!(calls[0].system_context, None);
    assert!(calls[0].args.windows(2).any(|w| w[0] == "--add-dir" && Path::new(&w[1]) == fx.extra_dir));
    assert!(calls[1].args.windows(2).any(|w| w == ["--conversation", "agy-conv-303"]));
}

#[test]
fn cross_engine_native_channels_keep_user_prompt_clean_and_never_expose_board() {
    let fx = CleanAssetFixture::new("native-channels");
    let ws = SharedWorkspace::discover_or_load(&fx.paths, &fx.repo).unwrap();
    let switcher = fx.build_switcher(true);
    let mut session = Session::create(&fx.paths, &ws, Some("s-clean".into())).unwrap();
    session.add_member(&fx.paths, &ws, "main", WorkspaceMode::Share, AllocateOptions::default()).unwrap();

    let skill_path = fx.root.join("skills/rust-check/SKILL.md");
    fs::create_dir_all(skill_path.parent().unwrap()).unwrap();
    fs::write(&skill_path, "---\nname: rust-check\ndescription: check\n---\n").unwrap();

    let bridged_rot = RotationOptions {
        agy_bridge_override: Some(true),
        ..Default::default()
    };

    let p1 = "先改 README";
    let r1 = run_member_turn(
        &fx.paths, &ws, &mut session, "main", &switcher,
        &RouteRequest { preferred_engine: Some(EngineKind::Pi), ..Default::default() },
        &RunOptions { prompt: p1.into(), ..Default::default() },
        &bridged_rot, &mut |_| {},
    ).unwrap();
    assert_eq!(r1.carried_turns, 0);
    assert_eq!(r1.projection_channel, ProjectionChannel::None);

    let p2 = "复核 Pi 的修改";
    let r2 = run_member_turn(
        &fx.paths, &ws, &mut session, "main", &switcher,
        &RouteRequest { preferred_engine: Some(EngineKind::Codex), ..Default::default() },
        &RunOptions { prompt: p2.into(), ..Default::default() },
        &bridged_rot, &mut |_| {},
    ).unwrap();
    assert_eq!(r2.selected.work_dir, r1.selected.work_dir);
    assert_eq!(r2.carried_turns, 1);
    assert!(matches!(r2.projection_channel, ProjectionChannel::CodexNativeRollout { turns_written: 1, .. }));

    let p3 = "最终整理并收尾";
    let mut agy_events = Vec::new();
    let r3 = run_member_turn(
        &fx.paths, &ws, &mut session, "main", &switcher,
        &RouteRequest { preferred_engine: Some(EngineKind::Agy), ..Default::default() },
        &RunOptions { prompt: p3.into(), ..Default::default() },
        &bridged_rot, &mut |ev| agy_events.push(ev.clone()),
    ).unwrap();
    assert_eq!(r3.selected.work_dir, r1.selected.work_dir);
    assert_eq!(r3.carried_turns, 2);
    assert!(matches!(r3.projection_channel, ProjectionChannel::AgyPreInvocationHook { turns_summarized: 2, .. }));
    assert!(!agy_events.iter().any(|e| matches!(e, AgentEvent::ToolEnd { tool_name, .. } if tool_name == "system_message")));

    // 切回 Pi：合成含前 3 轮的 v3 JSONL 并通过 `--session <file>` 传入 + 原生挂载 `--skill`。
    let p4 = "回到 Pi 续聊";
    let r4 = run_member_turn(
        &fx.paths, &ws, &mut session, "main", &switcher,
        &RouteRequest { preferred_engine: Some(EngineKind::Pi), ..Default::default() },
        &RunOptions { prompt: p4.into(), skill_paths: vec![skill_path.clone()], ..Default::default() },
        &bridged_rot, &mut |_| {},
    ).unwrap();
    assert_eq!(r4.selected.work_dir, r1.selected.work_dir);
    assert!(matches!(r4.projection_channel, ProjectionChannel::PiNativeSession { turns_written: 3, .. }));

    // 全程绝不创建或暴露白板，业务仓库无多余文件，仅在 `~/.aperture` 生成纯净 transcript.jsonl。
    assert!(!session.board_path(&fx.paths).exists());
    assert!(!fx.repo.join(".aperture").exists());
    let turns = transcript::read_all_turns(&session.transcript_path(&fx.paths)).unwrap();
    assert_eq!(turns.len(), 4);

    let calls = fx.read_captured();
    assert_eq!(calls.len(), 4);
    assert_eq!(
        calls.iter().map(|c| c.mode.as_str()).collect::<Vec<_>>(),
        vec!["pi", "codex", "agy", "pi"]
    );
    assert!(calls.iter().all(|c| !c.has_board_env));
    assert!(calls.iter().all(|c| normalize_path(Path::new(&c.cwd)) == r1.selected.work_dir));

    // 所有 4 轮收到的用户输入必须 100% 等于原始 prompt，零系统模板掺杂！
    assert_eq!(calls[0].prompt, p1);
    assert_eq!(calls[1].prompt, p2);
    assert_eq!(calls[2].prompt, p3);
    assert_eq!(calls[3].prompt, p4);

    // 验证各家真原生通道：第 1 轮零注入；Codex 合成 rollout JSONL；Agy 走 PreInvocation Hook 零假 AGENTS.md；Pi 走 `--session <v3.jsonl>` + `--skill`。
    assert_eq!(calls[0].system_context, None);
    assert_eq!(calls[1].system_context, None);
    let rollout_raw = calls[1].codex_rollout_content.as_deref().unwrap();
    assert!(rollout_raw.contains("session_meta"));
    assert!(rollout_raw.contains("先改 README"));
    assert!(rollout_raw.contains("Pi完成初版改动"));
    assert!(calls[1].args.contains(&"resume".to_string()));

    assert!(!calls[2].args.iter().any(|a| a.contains("context-main")));
    let hook_payload = calls[2].agy_hook_payload.as_deref().unwrap();
    assert!(hook_payload.contains("[Session Checkpoint Summary]"));
    assert!(hook_payload.contains("Turn #1 (pi:default)"));
    assert!(hook_payload.contains("Turn #2 (codex:default)"));

    assert_eq!(calls[3].system_context, None);
    let pi_session_raw = calls[3].pi_session_content.as_deref().unwrap();
    assert!(pi_session_raw.contains("\"version\":3"));
    assert!(pi_session_raw.contains("先改 README"));
    assert!(pi_session_raw.contains("Codex已复核修改"));
    assert!(pi_session_raw.contains("Agy收尾完成"));
    assert_eq!(calls[3].skills, vec![skill_path.to_string_lossy().into_owned()]);
    assert!(calls[3].args.iter().any(|a| a == "--session"));

    session.remove_member(&fx.paths, "main", true).unwrap();
}
