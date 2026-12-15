//! M0b 运行时集成测试：离线确定性验证进程树清理、JSONL 流式事件、无损传参、续聊与超时强杀。

mod support;

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aperture_core::engine::event::{AgentEvent, RunOptions, TurnStatus};
use aperture_core::engine::launch::prepare_launch;
use aperture_core::engine::pi::run_pi_turn;
use aperture_core::engine::switcher::{EngineKind, EngineProfile, RouteRequest, StaticSwitcher};
use aperture_core::infra::paths::{AperturePaths, normalize_path};
use aperture_core::infra::process::{ManagedChild, headless_command, is_process_alive};
use aperture_core::session::{Session, WorkspaceMode};
use aperture_core::workspace::SharedWorkspace;
use aperture_core::workspace::worktree::AllocateOptions;

static NEXT_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct RuntimeFixture {
    root: PathBuf,
    repo: PathBuf,
    bin_dir: PathBuf,
    paths: AperturePaths,
}

impl RuntimeFixture {
    fn new(name: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = NEXT_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = normalize_path(
            &std::env::temp_dir().join(format!("aperture-m0b-{name}-{nanos}-{seq}")),
        );
        let repo = root.join("repo");
        let home = root.join("aperture-home");
        let bin_dir = root.join("mock-bin");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&bin_dir).unwrap();

        run_git(&repo, &["init"]);
        run_git(&repo, &["config", "user.name", "Aperture Test"]);
        run_git(&repo, &["config", "user.email", "test@aperture.local"]);
        fs::write(repo.join("README.md"), "# Runtime Test\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "init"]);

        Self {
            root,
            repo,
            bin_dir,
            paths: AperturePaths::from_root(home),
        }
    }

    /// 生成模拟 `pi.cmd -> node mock.js` 的跨平台包装脚本。
    fn write_mock_pi(&self, stem: &str, js_body: &str) -> PathBuf {
        let js_path = self.bin_dir.join(format!("{stem}.js"));
        fs::write(&js_path, js_body).unwrap();

        #[cfg(windows)]
        {
            let cmd_path = self.bin_dir.join(format!("{stem}.cmd"));
            let script = format!("@ECHO off\r\nnode \"%~dp0{stem}.js\" %*\r\n");
            fs::write(&cmd_path, script).unwrap();
            cmd_path
        }

        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            let sh_path = self.bin_dir.join(format!("{stem}.sh"));
            let script = format!("#!/bin/sh\nexec node \"$(dirname \"$0\")/{stem}.js\" \"$@\"\n");
            fs::write(&sh_path, script).unwrap();
            let mut perms = fs::metadata(&sh_path).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&sh_path, perms).unwrap();
            sh_path
        }
    }
}

impl Drop for RuntimeFixture {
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

fn wait_until_dead(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !is_process_alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    !is_process_alive(pid)
}

fn make_pi_switcher(binary: PathBuf) -> StaticSwitcher {
    StaticSwitcher::new(vec![EngineProfile {
        name: "pi-mock".to_string(),
        engine: EngineKind::Pi,
        binary: Some(binary),
        model: None,
        isolated_home: false,
        extra_env: BTreeMap::new(),
    }])
}

const TREE_HELPER_SRC: &str = r#"
use std::io::Write;
use std::process::{Command as ProcCmd, Stdio};
use std::time::Duration;

fn main() {
    if std::env::args().any(|a| a == "--prewarm") {
        return;
    }
    if std::env::args().any(|a| a == "--grandchild") {
        std::thread::sleep(Duration::from_secs(60));
        return;
    }
    let exe = std::env::current_exe().expect("current_exe");
    let mut gc = ProcCmd::new(exe);
    gc.arg("--grandchild")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        gc.creation_flags(0x0800_0000);
    }
    let child = gc.spawn().expect("spawn grandchild");
    println!("{}", child.id());
    let _ = std::io::stdout().flush();
    std::thread::sleep(Duration::from_secs(60));
}
"#;

#[test]
fn windows_job_object_kills_entire_process_tree() {
    let helper_bin = support::compile_cached_fixture("m0b_tree_helper", TREE_HELPER_SRC);
    let _ = headless_command(&helper_bin)
        .arg("--prewarm")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    #[cfg(windows)]
    let mut cmd = {
        let mut c = headless_command("cmd");
        c.arg("/C").arg(&helper_bin);
        c
    };

    #[cfg(not(windows))]
    let mut cmd = headless_command(&helper_bin);

    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = ManagedChild::spawn(&mut cmd).expect("managed child should spawn");
    let cancel = child.cancel_handle();
    let stdout = child.take_stdout().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let grandchild_pid: u32 = line
        .trim()
        .parse()
        .expect("grandchild pid should be printed");

    assert!(
        is_process_alive(grandchild_pid),
        "grandchild process {grandchild_pid} should be alive before cancel"
    );

    cancel.cancel();
    let _ = child.wait();

    assert!(
        wait_until_dead(grandchild_pid, Duration::from_secs(3)),
        "grandchild process {grandchild_pid} survived process-tree kill"
    );
}

#[test]
fn pi_adapter_streams_jsonl_preserves_prompt_and_resumes_session() {
    let fx = RuntimeFixture::new("stream-resume");
    let mock_js = r#"
const fs = require("node:fs");
const args = process.argv.slice(2);
if (!args.includes("--mode") || args[args.indexOf("--mode") + 1] !== "json") {
  process.stderr.write("missing --mode json\n");
  process.exit(2);
}
const sidIdx = args.indexOf("--session-id");
const sessionArg = sidIdx >= 0 ? args[sidIdx + 1] : "none";
const prompt = fs.readFileSync(0, "utf8");
const reply = `prompt=[${prompt}]|session_arg=${sessionArg}|env_sess=${process.env.PI_CODING_AGENT_SESSION_DIR ? "yes" : "no"}`;
const emit = (obj) => process.stdout.write(JSON.stringify(obj) + "\n");
emit({ type: "session", version: 3, id: "pi-sess-001", timestamp: "2026-12-10T00:00:00Z", cwd: process.cwd() });
emit({ type: "agent_start" });
emit({ type: "turn_start" });
emit({ type: "message_update", assistantMessageEvent: { type: "thinking_delta", contentIndex: 0, delta: "分析需求..." } });
emit({ type: "message_update", assistantMessageEvent: { type: "text_delta", contentIndex: 1, delta: "收到：" } });
emit({ type: "tool_execution_start", toolCallId: "call_1", toolName: "read", args: { path: "README.md" } });
emit({ type: "tool_execution_end", toolCallId: "call_1", toolName: "read", result: { content: [{ type: "text", text: "ok" }] }, isError: false, durationMs: 7 });
emit({ type: "message_update", assistantMessageEvent: { type: "text_delta", contentIndex: 1, delta: reply } });
emit({ type: "message_end", message: { role: "assistant", content: [{ type: "text", text: "收到：" + reply }], stopReason: "stop" } });
emit({ type: "turn_end", message: { role: "assistant" }, toolResults: [] });
emit({ type: "agent_end", messages: [], willRetry: false });
emit({ type: "agent_settled", aborted: false });
"#;
    let mock_bin = fx.write_mock_pi("mock-pi", mock_js);
    let switcher = make_pi_switcher(mock_bin);

    let ws = SharedWorkspace::discover_or_load(&fx.paths, &fx.repo).unwrap();
    let mut session = Session::create(&fx.paths, &ws, Some("m0b-s1".to_string())).unwrap();
    session
        .add_member(
            &fx.paths,
            &ws,
            "main",
            WorkspaceMode::Share,
            AllocateOptions::default(),
        )
        .unwrap();

    // 第一轮：验证多行中文、引号、& 与 %PATH% 通过 stdin 无损穿越 .cmd 壳。
    let tricky_prompt = "你好 \"Aperture\"\n第二行 & %PATH%";
    let ctx1 = prepare_launch(
        &fx.paths,
        &ws,
        &session,
        "main",
        &switcher,
        &RouteRequest {
            preferred_engine: Some(EngineKind::Pi),
            ..Default::default()
        },
    )
    .unwrap();

    let mut events1 = Vec::new();
    let res1 = run_pi_turn(
        &ctx1,
        &RunOptions {
            prompt: tricky_prompt.to_string(),
            ..Default::default()
        },
        &mut |ev| events1.push(ev.clone()),
    )
    .unwrap();

    assert_eq!(res1.status, TurnStatus::Completed);
    assert_eq!(res1.native_session_id.as_deref(), Some("pi-sess-001"));
    assert_eq!(res1.thinking_text, "分析需求...");
    assert!(res1.final_text.contains(&format!("prompt=[{tricky_prompt}]")));
    assert!(res1.final_text.contains("session_arg=none"));
    assert!(res1.final_text.contains("env_sess=yes"));
    assert!(events1.iter().any(|e| matches!(e, AgentEvent::ToolStart { .. })));
    assert!(events1.iter().any(|e| matches!(e, AgentEvent::ToolEnd { duration_ms: Some(7), .. })));

    assert!(!fx.paths.accounts_dir().exists());
    assert!(fx.paths.session_native_engine_dir("m0b-s1", "pi").is_dir());

    // 记录入驻引擎、档案名与原生会话 ID，第二轮重新加载会话应自动继承并带上 `--session-id`。
    session
        .record_engine_run(
            &fx.paths,
            "main",
            "pi",
            "pi-mock",
            res1.native_session_id.as_deref(),
        )
        .unwrap();
    let reloaded = Session::load(&fx.paths, "m0b-s1").unwrap();
    let main_member = reloaded.member("main").unwrap();
    assert_eq!(main_member.active_engine.as_deref(), Some("pi"));
    assert_eq!(main_member.active_profile.as_deref(), Some("pi-mock"));

    let ctx2 = prepare_launch(
        &fx.paths,
        &ws,
        &reloaded,
        "main",
        &switcher,
        &RouteRequest::default(),
    )
    .unwrap();
    assert_eq!(ctx2.native_session_id.as_deref(), Some("pi-sess-001"));

    let res2 = run_pi_turn(
        &ctx2,
        &RunOptions {
            prompt: "继续".to_string(),
            ..Default::default()
        },
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(res2.status, TurnStatus::Completed);
    assert!(res2.final_text.contains("session_arg=pi-sess-001"));

    session.remove_member(&fx.paths, "main", true).unwrap();
}

#[test]
fn pi_adapter_timeout_kills_process_tree_without_orphans() {
    let fx = RuntimeFixture::new("timeout-kill");
    let hang_js = r#"
process.stdout.write(JSON.stringify({
  type: "session",
  version: 3,
  id: "node-pid-" + process.pid,
  timestamp: "2026-12-10T00:00:00Z",
  cwd: "."
}) + "\n");
setTimeout(() => {}, 60000);
"#;
    let mock_bin = fx.write_mock_pi("mock-pi-hang", hang_js);
    let switcher = make_pi_switcher(mock_bin);

    let ws = SharedWorkspace::discover_or_load(&fx.paths, &fx.repo).unwrap();
    let mut session = Session::create(&fx.paths, &ws, Some("m0b-timeout".to_string())).unwrap();
    session
        .add_member(
            &fx.paths,
            &ws,
            "main",
            WorkspaceMode::Inherit,
            AllocateOptions::default(),
        )
        .unwrap();

    let ctx = prepare_launch(
        &fx.paths,
        &ws,
        &session,
        "main",
        &switcher,
        &RouteRequest {
            preferred_engine: Some(EngineKind::Pi),
            ..Default::default()
        },
    )
    .unwrap();

    let started = Instant::now();
    let mut node_pid: Option<u32> = None;
    let res = run_pi_turn(
        &ctx,
        &RunOptions {
            prompt: "hang".to_string(),
            timeout: Some(Duration::from_millis(700)),
            ..Default::default()
        },
        &mut |ev| {
            if let AgentEvent::SessionReady { native_session_id, .. } = ev {
                if let Some(pid_str) = native_session_id.strip_prefix("node-pid-") {
                    node_pid = pid_str.parse::<u32>().ok();
                }
            }
        },
    )
    .unwrap();

    let elapsed = started.elapsed();
    assert_eq!(res.status, TurnStatus::TimedOut);
    assert!(elapsed < Duration::from_secs(5), "timeout cleanup took too long: {elapsed:?}");

    let pid = node_pid.expect("mock hang script should have emitted inner node pid");
    assert!(
        wait_until_dead(pid, Duration::from_secs(3)),
        "inner node process {pid} survived timeout termination"
    );
}

#[test]
fn pi_adapter_detects_error_and_aborted_on_zero_exit_code() {
    let fx = RuntimeFixture::new("zero-exit-errors");
    let status_js = r#"
const fs = require("node:fs");
const prompt = fs.readFileSync(0, "utf8").trim();
const emit = (obj) => process.stdout.write(JSON.stringify(obj) + "\n");
emit({ type: "session", version: 3, id: "s-status", timestamp: "2026-12-10T00:00:00Z", cwd: "." });
if (prompt === "emit-error") {
  emit({ type: "message_end", message: { role: "assistant", content: [], stopReason: "error", errorMessage: "rate limit exceeded" } });
  emit({ type: "agent_settled", aborted: false });
} else {
  emit({ type: "agent_settled", aborted: true });
}
process.exit(0);
"#;
    let mock_bin = fx.write_mock_pi("mock-pi-status", status_js);
    let switcher = make_pi_switcher(mock_bin);

    let ws = SharedWorkspace::discover_or_load(&fx.paths, &fx.repo).unwrap();
    let mut session = Session::create(&fx.paths, &ws, Some("m0b-status".to_string())).unwrap();
    session
        .add_member(
            &fx.paths,
            &ws,
            "main",
            WorkspaceMode::Inherit,
            AllocateOptions::default(),
        )
        .unwrap();

    let ctx = prepare_launch(
        &fx.paths,
        &ws,
        &session,
        "main",
        &switcher,
        &RouteRequest {
            preferred_engine: Some(EngineKind::Pi),
            ..Default::default()
        },
    )
    .unwrap();

    let err_res = run_pi_turn(
        &ctx,
        &RunOptions {
            prompt: "emit-error".to_string(),
            ..Default::default()
        },
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(err_res.exit_code, Some(0));
    assert_eq!(err_res.status, TurnStatus::Failed);
    assert!(
        err_res
            .error_message
            .as_deref()
            .unwrap_or("")
            .contains("rate limit exceeded")
    );

    let abort_res = run_pi_turn(
        &ctx,
        &RunOptions {
            prompt: "emit-aborted".to_string(),
            ..Default::default()
        },
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(abort_res.exit_code, Some(0));
    assert_eq!(abort_res.status, TurnStatus::Aborted);
}
