//! M3 同级共享白板（`board.jsonl`）、便携 Markdown 技能与硬熔断 `@mention` 唤醒测试：
//! 验证白板 100% 懒创建、`@all`/自提及过滤/邮箱与代码块免疫、`~/.aperture/skills/*.md` 便携技能解析、
//! 多成员跨引擎 `@mention` 交接保持 `transcript.jsonl` 纯净，以及 `@a <-> @b` 乒乓死循环确定性硬熔断。

mod support;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use aperture_core::collab::{
    WakeupConfig, append_post, dispatch_board_wakeups, format_board_context, list_skills,
    parse_mentions, read_posts_since, resolve_skill_path, skills_dir,
};
use aperture_core::engine::event::{AgentEvent, RunOptions, TurnStatus};
use aperture_core::engine::rotate::{RotationOptions, run_member_turn};
use aperture_core::engine::switcher::{EngineKind, EngineProfile, RouteRequest, StaticSwitcher};
use aperture_core::infra::paths::{AperturePaths, normalize_path, strip_verbatim_prefix};
use aperture_core::session::{Session, WorkspaceMode, transcript};
use aperture_core::workspace::SharedWorkspace;
use aperture_core::workspace::worktree::AllocateOptions;
use serde::Deserialize;

static NEXT_M3_SEQ: AtomicU64 = AtomicU64::new(1);
static COLLAB_MOCK_BIN: OnceLock<PathBuf> = OnceLock::new();
const BASE_MOCK_CLI_SRC: &str = include_str!("fixtures/mock_cli.rs");

fn collab_mock_cli_binary() -> &'static PathBuf {
    COLLAB_MOCK_BIN.get_or_init(|| {
        let patched_src = build_member_aware_mock_src();
        let bin = support::compile_cached_fixture("collab_member_mock", &patched_src);
        let _ = support::headless_cmd(&bin)
            .env("MOCK_MODE", "codex")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        bin
    })
}

/// 基于 `fixtures/mock_cli.rs` 注入按 `APERTURE_MEMBER` 读取自定义回复的能力，不改动共享夹具源文件。
fn build_member_aware_mock_src() -> String {
    let helper = r#"
fn mock_member_reply(default_text: &str) -> String {
    if let Ok(member) = env::var("APERTURE_MEMBER") {
        let key = format!("MOCK_REPLY_{}", member.to_ascii_uppercase().replace('-', "_"));
        if let Ok(custom) = env::var(&key) {
            return esc(&custom);
        }
    }
    default_text.to_string()
}
"#;
    let with_helper = BASE_MOCK_CLI_SRC.replace("fn main() {", &format!("{helper}\nfn main() {{"));
    assert!(
        with_helper.contains("fn mock_member_reply"),
        "expected fn main() anchor in mock_cli.rs"
    );

    let pi_target = r##"println!(r#"{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"Pi完成初版改动"}}],"stopReason":"stop"}}}}"#);"##;
    let pi_replacement = r##"println!(r#"{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"{}"}}],"stopReason":"stop"}}}}"#, mock_member_reply("Pi完成初版改动"));"##;
    assert!(
        with_helper.contains(pi_target),
        "expected pi reply line in mock_cli.rs"
    );

    let codex_target = r##"println!(r#"{{"type":"item.completed","item":{{"id":"msg-1","type":"agent_message","phase":"final_answer","text":"Codex已复核修改"}}}}"#);"##;
    let codex_replacement = r##"println!(r#"{{"type":"item.completed","item":{{"id":"msg-1","type":"agent_message","phase":"final_answer","text":"{}"}}}}"#, mock_member_reply("Codex已复核修改"));"##;
    assert!(
        with_helper.contains(codex_target),
        "expected codex reply line in mock_cli.rs"
    );

    with_helper
        .replace(pi_target, pi_replacement)
        .replace(codex_target, codex_replacement)
}

#[derive(Debug, Deserialize)]
struct CapturedCollabCall {
    mode: String,
    prompt: String,
    system_context: Option<String>,
    skills: Vec<String>,
    has_board_env: bool,
}

struct CollabFixture {
    root: PathBuf,
    repo: PathBuf,
    capture_file: PathBuf,
    paths: AperturePaths,
}

impl CollabFixture {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = NEXT_M3_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = normalize_path(
            &std::env::temp_dir().join(format!("aperture-m3-{label}-{nanos}-{seq}")),
        );
        let repo = root.join("repo");
        let home = root.join("aperture-home");
        let capture_file = root.join("captured_calls.jsonl");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&home).unwrap();

        run_git(&repo, &["init"]);
        run_git(&repo, &["config", "user.name", "Aperture Test"]);
        run_git(&repo, &["config", "user.email", "test@aperture.local"]);
        fs::write(repo.join("README.md"), "# Collab Board Test\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "init"]);

        Self {
            root,
            repo,
            capture_file,
            paths: AperturePaths::from_root(home),
        }
    }

    fn build_switcher(&self, replies: &[(&str, &str)]) -> StaticSwitcher {
        let bin = collab_mock_cli_binary().clone();
        let cap_str = strip_verbatim_prefix(&self.capture_file)
            .to_string_lossy()
            .into_owned();
        let make = |engine: EngineKind| {
            let mut env = BTreeMap::new();
            env.insert("MOCK_MODE".to_string(), engine.as_str().to_string());
            env.insert("MOCK_CAPTURE_FILE".to_string(), cap_str.clone());
            for (member, text) in replies {
                let key = format!(
                    "MOCK_REPLY_{}",
                    member.to_ascii_uppercase().replace('-', "_")
                );
                env.insert(key, (*text).to_string());
            }
            EngineProfile {
                name: "default".to_string(),
                engine,
                binary: Some(bin.clone()),
                model: None,
                isolated_home: matches!(engine, EngineKind::Codex | EngineKind::Claude),
                extra_env: env,
            }
        };
        StaticSwitcher::new(vec![make(EngineKind::Pi), make(EngineKind::Codex)])
    }

    fn read_captured(&self) -> Vec<CapturedCollabCall> {
        let raw = fs::read_to_string(&self.capture_file).unwrap_or_default();
        raw.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

impl Drop for CollabFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn run_git(dir: &Path, args: &[&str]) {
    let out = support::headless_cmd("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn board_stays_100_percent_lazy_until_first_valid_post_and_truncates_digest() {
    let fx = CollabFixture::new("lazy-board");
    let ws = SharedWorkspace::discover_or_load(&fx.paths, &fx.repo).unwrap();
    let switcher = fx.build_switcher(&[]);
    let mut session = Session::create(&fx.paths, &ws, Some("s-lazy".into())).unwrap();
    session
        .add_member(
            &fx.paths,
            &ws,
            "coder",
            WorkspaceMode::Inherit,
            AllocateOptions::default(),
        )
        .unwrap();

    let board_path = session.board_path(&fx.paths);
    assert!(!board_path.exists());
    assert!(read_posts_since(&board_path, 0).unwrap().is_empty());
    assert_eq!(format_board_context(&[], "coder"), None);

    // 未发帖时即使调用唤醒调度器也绝不触盘生成 board.jsonl。
    let empty_report = dispatch_board_wakeups(
        &fx.paths,
        &ws,
        &mut session,
        &switcher,
        &RotationOptions::default(),
        WakeupConfig::default(),
        1,
        &mut |_, _| {},
    )
    .unwrap();
    assert!(empty_report.steps.is_empty());
    assert!(!empty_report.halted_by_limit);
    assert!(!board_path.exists());

    // 非法作者或空白正文被拒绝，仍不生成 board.jsonl。
    let members = vec!["coder".to_string()];
    assert!(append_post(&board_path, "../bad", "hello", &members).is_err());
    assert!(append_post(&board_path, "user", "   \n\t  ", &members).is_err());
    assert!(!board_path.exists());

    // 首次合法发帖才懒创建 board.jsonl，seq 从 1 递增。
    let p1 = append_post(&board_path, "user", "请 @coder 先看结构", &members).unwrap();
    assert!(board_path.is_file());
    assert_eq!(p1.seq, 1);
    assert_eq!(p1.mentions, vec!["coder".to_string()]);

    let huge_log = "日志片段".repeat(300);
    let p2 = append_post(&board_path, "coder", &huge_log, &members).unwrap();
    assert_eq!(p2.seq, 2);

    let since_1 = read_posts_since(&board_path, 1).unwrap();
    assert_eq!(since_1.len(), 1);
    assert_eq!(since_1[0].seq, 2);

    let all_posts = read_posts_since(&board_path, 0).unwrap();
    let digest = format_board_context(&all_posts, "coder").unwrap();
    assert!(digest.starts_with("[Shared Board Updates for coder]"));
    assert!(digest.contains("#1 @user: 请 @coder 先看结构"));
    assert!(digest.contains("#2 @coder: "));
    assert!(digest.ends_with("..."));
    assert!(digest.chars().count() < 700);
}

#[test]
fn mention_parsing_handles_all_self_exclusion_emails_and_code_spans() {
    let valid = vec![
        "coder".to_string(),
        "reviewer".to_string(),
        "qa_bot".to_string(),
        "doc-writer".to_string(),
    ];

    let body = "\
Contact lead@reviewer.com or user_1@coder.org or tag+1@qa_bot.dev.
Inline code `@reviewer` and ``skip `@qa_bot` here`` must not wake anyone.
```rust
// Inside fenced block: @doc-writer and @all should be ignored
let email = \"a@coder.io\";
```
~~~
@qa_bot inside tilde fence
~~~
Unmatched backtick ` should not swallow (@doc-writer), 请@reviewer复核，然后通知 @all 与 @coder/@ghost!";

    let mentions = parse_mentions(body, &valid, "coder");
    assert_eq!(
        mentions,
        vec![
            "doc-writer".to_string(),
            "reviewer".to_string(),
            "qa_bot".to_string(),
        ]
    );
}

#[test]
fn portable_markdown_skills_resolve_and_mount_into_engine_turn() {
    let fx = CollabFixture::new("portable-skills");
    assert!(list_skills(&fx.paths).unwrap().is_empty());
    assert!(!skills_dir(&fx.paths).exists());

    let global_skills = skills_dir(&fx.paths);
    fs::create_dir_all(&global_skills).unwrap();
    fs::write(
        global_skills.join("rust-review.md"),
        "# Rust Review\nCheck unsafe blocks.\n",
    )
    .unwrap();
    fs::write(
        global_skills.join("api_check.md"),
        "# API Check\nVerify public signatures.\n",
    )
    .unwrap();
    fs::write(global_skills.join("README.txt"), "ignored non-md").unwrap();

    assert_eq!(
        list_skills(&fx.paths).unwrap(),
        vec!["api_check".to_string(), "rust-review".to_string()]
    );

    let by_name = resolve_skill_path(&fx.paths, "rust-review").unwrap();
    let by_filename = resolve_skill_path(&fx.paths, "rust-review.md").unwrap();
    assert_eq!(by_name, by_filename);
    assert!(by_name.ends_with(Path::new("skills/rust-review.md")));

    let external_skill = fx.root.join("custom-skill.md");
    fs::write(&external_skill, "# Custom External Skill\n").unwrap();
    assert_eq!(
        resolve_skill_path(&fx.paths, &external_skill.to_string_lossy()).unwrap(),
        normalize_path(&external_skill)
    );

    assert!(resolve_skill_path(&fx.paths, "../escape").is_err());
    assert!(resolve_skill_path(&fx.paths, "missing_skill").is_err());

    // 将解析出的便携 Markdown 技能挂载进真实 mock_cli 执行轮次，验证原生 `--skill` 透传。
    let ws = SharedWorkspace::discover_or_load(&fx.paths, &fx.repo).unwrap();
    let switcher = fx.build_switcher(&[]);
    let mut session = Session::create(&fx.paths, &ws, Some("s-skill".into())).unwrap();
    session
        .add_member(
            &fx.paths,
            &ws,
            "main",
            WorkspaceMode::Inherit,
            AllocateOptions::default(),
        )
        .unwrap();

    let rot = run_member_turn(
        &fx.paths,
        &ws,
        &mut session,
        "main",
        &switcher,
        &RouteRequest {
            preferred_engine: Some(EngineKind::Pi),
            ..Default::default()
        },
        &RunOptions {
            prompt: "按技能审阅代码".into(),
            skill_paths: vec![by_name.clone()],
            ..Default::default()
        },
        &RotationOptions::default(),
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(rot.result.status, TurnStatus::Completed);

    let calls = fx.read_captured();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].skills, vec![by_name.to_string_lossy().into_owned()]);
}

#[test]
fn multi_member_mention_handoff_delivers_board_via_system_context_and_keeps_transcript_clean() {
    let fx = CollabFixture::new("handoff");
    let ws = SharedWorkspace::discover_or_load(&fx.paths, &fx.repo).unwrap();
    let switcher = fx.build_switcher(&[
        (
            "coder",
            "已完成解析器实现；请 @reviewer 交叉复核（自提 @coder 应被忽略）",
        ),
        ("reviewer", "复核通过，边界与测试均干净。"),
    ]);

    let mut session = Session::create(&fx.paths, &ws, Some("s-handoff".into())).unwrap();
    session
        .add_member(
            &fx.paths,
            &ws,
            "coder",
            WorkspaceMode::Share,
            AllocateOptions::default(),
        )
        .unwrap();
    session
        .add_member(
            &fx.paths,
            &ws,
            "reviewer",
            WorkspaceMode::Inherit,
            AllocateOptions::default(),
        )
        .unwrap();
    // 分别绑定到 Pi 与 Codex，验证跨成员、跨引擎同级白板协作。
    session
        .record_engine_run(&fx.paths, "coder", "pi", "default", None)
        .unwrap();
    session
        .record_engine_run(&fx.paths, "reviewer", "codex", "default", None)
        .unwrap();

    let board_path = session.board_path(&fx.paths);
    let roster = vec!["coder".to_string(), "reviewer".to_string()];
    let seed = append_post(&board_path, "user", "@coder 请实现共享白板模块", &roster).unwrap();

    let mut member_events: Vec<(String, AgentEvent)> = Vec::new();
    let report = dispatch_board_wakeups(
        &fx.paths,
        &ws,
        &mut session,
        &switcher,
        &RotationOptions::default(),
        WakeupConfig::default(),
        seed.seq,
        &mut |member, ev| member_events.push((member.to_string(), ev.clone())),
    )
    .unwrap();

    assert!(!report.halted_by_limit);
    assert_eq!(report.steps.len(), 2);
    assert_eq!(report.steps[0].hop, 1);
    assert_eq!(report.steps[0].triggered_by_seq, 1);
    assert_eq!(report.steps[0].member, "coder");
    assert_eq!(report.steps[0].status, TurnStatus::Completed);
    assert_eq!(report.steps[0].posted_seq, Some(2));

    assert_eq!(report.steps[1].hop, 2);
    assert_eq!(report.steps[1].triggered_by_seq, 2);
    assert_eq!(report.steps[1].member, "reviewer");
    assert_eq!(report.steps[1].status, TurnStatus::Completed);
    assert_eq!(report.steps[1].posted_seq, Some(3));
    assert!(member_events.iter().any(|(m, _)| m == "coder"));
    assert!(member_events.iter().any(|(m, _)| m == "reviewer"));

    let posts = read_posts_since(&board_path, 0).unwrap();
    assert_eq!(posts.len(), 3);
    assert_eq!(posts[1].author, "coder");
    assert_eq!(posts[1].mentions, vec!["reviewer".to_string()]);
    assert_eq!(posts[2].author, "reviewer");
    assert!(posts[2].mentions.is_empty());

    let calls = fx.read_captured();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].mode, "pi");
    assert_eq!(calls[1].mode, "codex");
    assert!(calls.iter().all(|c| !c.has_board_env));

    let coder_sys = calls[0].system_context.as_deref().unwrap();
    assert!(coder_sys.contains("[Shared Board Updates for coder]"));
    assert!(coder_sys.contains("#1 @user: @coder 请实现共享白板模块"));
    assert_eq!(
        calls[0].prompt,
        "Respond to board post #1 addressed to @coder."
    );

    let reviewer_sys = calls[1].system_context.as_deref().unwrap();
    assert!(reviewer_sys.contains("[Shared Board Updates for reviewer]"));
    assert!(reviewer_sys.contains("#1 @user: @coder 请实现共享白板模块"));
    assert!(reviewer_sys.contains("#2 @coder: 已完成解析器实现；请 @reviewer 交叉复核"));
    assert_eq!(
        calls[1].prompt,
        "Respond to board post #2 addressed to @reviewer."
    );

    // transcript.jsonl 必须保持简短干净，不混入白板摘要正文。
    let turns = transcript::read_all_turns(&session.transcript_path(&fx.paths)).unwrap();
    assert_eq!(turns.len(), 2);
    assert!(
        turns
            .iter()
            .all(|t| !t.user_prompt.contains("[Shared Board Updates"))
    );

    session.remove_member(&fx.paths, "coder", true).unwrap();
}

#[test]
fn circuit_breaker_terminates_ping_pong_loop_past_max_wakeups_per_round() {
    let fx = CollabFixture::new("circuit-breaker");
    let ws = SharedWorkspace::discover_or_load(&fx.paths, &fx.repo).unwrap();
    let switcher = fx.build_switcher(&[
        ("a", "@b ping-from-a"),
        ("b", "@a pong-from-b"),
    ]);

    let mut session = Session::create(&fx.paths, &ws, Some("s-breaker".into())).unwrap();
    session
        .add_member(
            &fx.paths,
            &ws,
            "a",
            WorkspaceMode::Inherit,
            AllocateOptions::default(),
        )
        .unwrap();
    session
        .add_member(
            &fx.paths,
            &ws,
            "b",
            WorkspaceMode::Inherit,
            AllocateOptions::default(),
        )
        .unwrap();

    let board_path = session.board_path(&fx.paths);
    let roster = vec!["a".to_string(), "b".to_string()];
    let seed = append_post(&board_path, "user", "@a 开始对拍检查", &roster).unwrap();

    let cfg = WakeupConfig::default();
    assert_eq!(cfg.max_wakeups_per_round, 4);

    let report = dispatch_board_wakeups(
        &fx.paths,
        &ws,
        &mut session,
        &switcher,
        &RotationOptions::default(),
        cfg,
        seed.seq,
        &mut |_, _| {},
    )
    .unwrap();

    assert!(report.halted_by_limit);
    assert_eq!(report.steps.len(), 4);
    assert_eq!(
        report
            .steps
            .iter()
            .map(|s| (s.hop, s.triggered_by_seq, s.member.as_str(), s.posted_seq))
            .collect::<Vec<_>>(),
        vec![
            (1, 1, "a", Some(2)),
            (2, 2, "b", Some(3)),
            (3, 3, "a", Some(4)),
            (4, 4, "b", Some(5)),
        ]
    );

    let posts = read_posts_since(&board_path, 0).unwrap();
    assert_eq!(posts.len(), 5);

    // 验证第 3 跳 `a` 二次唤醒时游标已跨过自身发帖 #2，仅增量读取 #3（绝不重放旧帖）。
    let calls = fx.read_captured();
    assert_eq!(calls.len(), 4);
    let a_second_sys = calls[2].system_context.as_deref().unwrap();
    assert!(a_second_sys.contains("#3 @b: @a pong-from-b"));
    assert!(!a_second_sys.contains("#1 @user:"));
    assert!(!a_second_sys.contains("#2 @a:"));
}
