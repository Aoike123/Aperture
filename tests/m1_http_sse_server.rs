//! M1 本地 HTTP + SSE 控制面与纯暗房 Web 工作台端到端集成测试：
//! 覆盖回环地址安全门禁、`GET /`、`GET /api/status`、会话与 `share` Worktree 成员创建、
//! 实时 SSE 流式事件订阅、重复并发轮次 `409` 防护、Windows Job Object / Unix 进程组实时强杀取消、
//! `#seq` 白板发布与 `@mention` 唤醒，以及 Worktree 差异检视与合入释放。

mod support;

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aperture_core::engine::switcher::{EngineKind, EngineProfile, StaticSwitcher};
use aperture_core::infra::paths::{AperturePaths, normalize_path};
use aperture_core::infra::process::is_process_alive;
use aperture_core::server::{ServerConfig, start_server};
use serde_json::{Value, json};

static NEXT_TEST_SEQ: AtomicU64 = AtomicU64::new(1);
static SLOW_MOCK_BIN: OnceLock<PathBuf> = OnceLock::new();

const SLOW_MOCK_SRC: &str = r#"
use std::io::{Read, Write};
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
    let mut buf = String::new();
    let _ = std::io::stdin().read_to_string(&mut buf);
    let exe = std::env::current_exe().expect("current_exe");
    let mut gc_cmd = ProcCmd::new(exe);
    gc_cmd
        .arg("--grandchild")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        gc_cmd.creation_flags(0x0800_0000);
    }
    let grandchild = gc_cmd.spawn().expect("grandchild spawn");
    let pid = std::process::id();
    let gpid = grandchild.id();
    println!(
        "{{\"type\":\"session\",\"version\":3,\"id\":\"slow-{pid}-{gpid}\",\"timestamp\":\"2026-12-10T00:00:00Z\",\"cwd\":\".\"}}"
    );
    let _ = std::io::stdout().flush();
    std::thread::sleep(Duration::from_secs(60));
}
"#;

fn mock_cli_binary() -> PathBuf {
    support::shared_mock_cli_binary()
}

fn slow_mock_binary() -> &'static PathBuf {
    SLOW_MOCK_BIN.get_or_init(|| {
        let bin = support::compile_cached_fixture("slow_mock_http", SLOW_MOCK_SRC);
        let _ = support::headless_cmd(&bin)
            .arg("--prewarm")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        bin
    })
}

struct ServerTestFixture {
    root: PathBuf,
    repo: PathBuf,
    paths: AperturePaths,
}

impl ServerTestFixture {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let seq = NEXT_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = normalize_path(&std::env::temp_dir().join(format!("aperture-srv-{tag}-{nanos}-{seq}")));
        let repo = root.join("repo");
        let home = root.join("aperture-home");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(home.join("skills")).unwrap();
        fs::write(home.join("skills/clean-audit.md"), "---\nname: clean-audit\n---\nAudit cleanly.\n").unwrap();

        run_git(&repo, &["init"]);
        run_git(&repo, &["config", "user.name", "Aperture Server Test"]);
        run_git(&repo, &["config", "user.email", "server@aperture.local"]);
        fs::write(repo.join("README.md"), "# Original Root Readme\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "initial commit"]);

        Self { root, repo, paths: AperturePaths::from_root(home) }
    }

    fn switcher(&self) -> StaticSwitcher {
        let fast_bin = mock_cli_binary().clone();
        let slow_bin = slow_mock_binary().clone();
        let make = |name: &str, engine: EngineKind, bin: PathBuf| {
            let mut env = BTreeMap::new();
            env.insert("MOCK_MODE".to_string(), engine.as_str().to_string());
            EngineProfile {
                name: name.to_string(),
                engine,
                binary: Some(bin),
                model: None,
                isolated_home: false,
                extra_env: env,
            }
        };
        StaticSwitcher::new(vec![
            make("default", EngineKind::Pi, fast_bin.clone()),
            make("default", EngineKind::Codex, fast_bin.clone()),
            make("default", EngineKind::Agy, fast_bin.clone()),
            make("default", EngineKind::Claude, fast_bin),
            make("slow", EngineKind::Pi, slow_bin),
        ])
    }
}

impl Drop for ServerTestFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn run_git(dir: &Path, args: &[&str]) {
    let out = support::headless_cmd("git").arg("-C").arg(dir).args(args).output().unwrap();
    assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
}

fn raw_http(
    addr: SocketAddr,
    method: &str,
    target: &str,
    body: Option<&Value>,
) -> (u16, BTreeMap<String, String>, String) {
    let mut stream = TcpStream::connect(addr).expect("connect to local server");
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let payload = body.map(|v| serde_json::to_vec(v).unwrap()).unwrap_or_default();
    let req_head = if body.is_some() {
        format!(
            "{method} {target} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        )
    } else {
        format!("{method} {target} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")
    };
    stream.write_all(req_head.as_bytes()).unwrap();
    if !payload.is_empty() {
        stream.write_all(&payload).unwrap();
    }
    stream.flush().unwrap();

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line).unwrap();
    let status: u16 = status_line.split_whitespace().nth(1).unwrap().parse().unwrap();

    let mut headers = BTreeMap::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let mut resp_body = String::new();
    reader.read_to_string(&mut resp_body).unwrap();
    (status, headers, resp_body)
}

fn json_http(addr: SocketAddr, method: &str, target: &str, body: Option<Value>) -> (u16, Value) {
    let (status, _headers, raw) = raw_http(addr, method, target, body.as_ref());
    let parsed: Value = serde_json::from_str(&raw)
        .unwrap_or_else(|e| panic!("expected JSON from {method} {target}, got `{raw}`: {e}"));
    (status, parsed)
}

/// 连接 `GET /api/sessions/<id>/events`，等待 `: connected` 引导帧到达后返回实时 JSON 事件通道。
fn connect_sse_client(addr: SocketAddr, session_id: &str) -> mpsc::Receiver<Value> {
    let mut stream = TcpStream::connect(addr).expect("connect SSE");
    stream.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let req = format!(
        "GET /api/sessions/{session_id}/events HTTP/1.1\r\nHost: {addr}\r\nAccept: text/event-stream\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).unwrap();
    stream.flush().unwrap();

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line).unwrap();
    assert!(status_line.contains("200"), "unexpected SSE status: {status_line}");
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if line.trim_end_matches(['\r', '\n']).is_empty() {
            break;
        }
    }
    let _ = reader.get_ref().set_read_timeout(None);

    let (ready_tx, ready_rx) = mpsc::channel();
    let (ev_tx, ev_rx) = mpsc::channel();
    thread::spawn(move || {
        let mut notified_ready = false;
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Err(_) => break,
                Ok(_) => {
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    if trimmed == ": connected" && !notified_ready {
                        notified_ready = true;
                        let _ = ready_tx.send(());
                    } else if let Some(json_str) = trimmed.strip_prefix("data: ") {
                        if let Ok(val) = serde_json::from_str::<Value>(json_str) {
                            if ev_tx.send(val).is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        }
    });
    ready_rx.recv_timeout(Duration::from_secs(15)).expect("SSE `: connected` preamble");
    ev_rx
}

fn recv_sse_until<F>(rx: &mpsc::Receiver<Value>, timeout: Duration, pred: F) -> Value
where
    F: Fn(&Value) -> bool,
{
    let deadline = Instant::now() + timeout;
    let mut seen = Vec::new();
    while Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(rem.min(Duration::from_millis(250))) {
            Ok(val) if pred(&val) => return val,
            Ok(val) => seen.push(val),
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    panic!("timed out waiting for matching SSE event; seen={seen:?}");
}

fn wait_until_dead(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !is_process_alive(pid) {
            return true;
        }
        thread::sleep(Duration::from_millis(40));
    }
    !is_process_alive(pid)
}

#[test]
fn non_loopback_bind_is_rejected_by_default() {
    let fx = ServerTestFixture::new("loopback-guard");
    let cfg = ServerConfig { bind_addr: "0.0.0.0:0".to_string(), allow_remote: false };
    let res = start_server(fx.paths.clone(), Some(fx.repo.clone()), fx.switcher(), cfg);
    let err = match res {
        Ok(_) => panic!("non-loopback bind should fail without allow_remote"),
        Err(e) => e,
    };
    assert!(err.contains("non-loopback"), "unexpected error: {err}");
}

#[test]
fn end_to_end_http_sse_turn_board_diff_merge_and_shutdown() {
    let fx = ServerTestFixture::new("e2e-workbench");
    let cfg = ServerConfig { bind_addr: "127.0.0.1:0".to_string(), allow_remote: false };
    let server = start_server(fx.paths.clone(), Some(fx.repo.clone()), fx.switcher(), cfg).unwrap();
    let addr = server.local_addr();
    assert!(addr.ip().is_loopback());

    // 1. GET / 返回零外部 CDN 的纯 D65 暗房工作台 HTML。
    let (html_status, html_headers, html_body) = raw_http(addr, "GET", "/", None);
    assert_eq!(html_status, 200);
    assert!(html_headers.get("content-type").unwrap().contains("text/html"));
    for hex in ["#0B0C0E", "#121417", "#181B20", "#E59A38", "#38A39D", "#E0483E"] {
        assert!(html_body.contains(hex), "missing palette token {hex}");
    }
    assert!(!html_body.contains("https://cdn"));

    // 2. GET /api/status 返回引擎槽位、只读额度账本与便携 Skill 列表。
    let (st_code, st_json) = json_http(addr, "GET", "/api/status", None);
    assert_eq!(st_code, 200);
    assert_eq!(st_json["app"], "aperture");
    assert!(st_json["skills"].as_array().unwrap().contains(&json!("clean-audit")));
    assert!(st_json["profiles"].as_array().unwrap().len() >= 4);

    // 3. POST /api/sessions 创建会话并自动挂载 inherit 的 main，再添加 share 的 worker。
    let (cr_code, cr_json) = json_http(
        addr,
        "POST",
        "/api/sessions",
        Some(json!({ "session_id": "http-sess-1", "add_default_member": true })),
    );
    assert_eq!(cr_code, 201);
    assert_eq!(cr_json["session_id"], "http-sess-1");

    let (ls_code, ls_json) = json_http(addr, "GET", "/api/sessions", None);
    assert_eq!(ls_code, 200);
    assert_eq!(ls_json["sessions"].as_array().unwrap().len(), 1);

    let (mb_code, mb_json) = json_http(
        addr,
        "POST",
        "/api/sessions/http-sess-1/members",
        Some(json!({ "name": "worker", "mode": "share" })),
    );
    assert_eq!(mb_code, 201);
    assert_eq!(mb_json["member"]["workspace_mode"], "share");
    assert!(mb_json["member"]["lease_id"].as_str().is_some());

    // 4. 先打开实时 SSE 流，再向 share 成员派发轮次（mock pi 会修改独立 Worktree 下的 README.md）。
    let sse_rx = connect_sse_client(addr, "http-sess-1");
    let (turn_code, turn_json) = json_http(
        addr,
        "POST",
        "/api/sessions/http-sess-1/turns",
        Some(json!({
            "member": "worker",
            "engine": "pi:default",
            "skill": "clean-audit",
            "prompt": "请在独立 worktree 中更新 README"
        })),
    );
    assert_eq!(turn_code, 202);
    assert_eq!(turn_json["accepted"], true);

    let done_ev = recv_sse_until(&sse_rx, Duration::from_secs(25), |v| {
        v["member"] == "worker" && v["event"]["type"] == "turn_completed"
    });
    assert_eq!(done_ev["event"]["status"], "completed");
    assert_eq!(done_ev["event"]["final_text"], "Pi完成初版改动");
    assert_eq!(fs::read_to_string(fx.repo.join("README.md")).unwrap(), "# Original Root Readme\n");

    // 5. GET /api/sessions/<id> 与 GET /api/sessions/<id>/trace 验证对话账本与轨迹看板。
    let (det_code, det_json) = json_http(addr, "GET", "/api/sessions/http-sess-1", None);
    assert_eq!(det_code, 200);
    assert_eq!(det_json["transcript"].as_array().unwrap().len(), 1);
    assert!(det_json["board"].as_array().unwrap().is_empty());

    let (tr_code, tr_json) = json_http(addr, "GET", "/api/sessions/http-sess-1/trace", None);
    assert_eq!(tr_code, 200);
    assert!(!tr_json["events"].as_array().unwrap().is_empty());
    assert!(tr_json["formatted"].as_str().unwrap().contains("Turn"));

    // 6. #seq 白板发布、按 since 增量读取及 wake=true 自动唤醒 @worker 成员并通过 SSE 推流。
    let (bp_code, bp_json) = json_http(
        addr,
        "POST",
        "/api/sessions/http-sess-1/board",
        Some(json!({ "author": "user", "body": "@worker 请在白板确认进度", "wake": true })),
    );
    assert_eq!(bp_code, 201);
    assert_eq!(bp_json["post"]["seq"], 1);
    assert_eq!(bp_json["post"]["mentions"], json!(["worker"]));

    let wake_done = recv_sse_until(&sse_rx, Duration::from_secs(25), |v| v["kind"] == "wakeup_completed");
    assert_eq!(wake_done["report"]["steps"].as_array().unwrap().len(), 1);

    let (bd_code, bd_json) = json_http(addr, "GET", "/api/sessions/http-sess-1/board?since=0", None);
    assert_eq!(bd_code, 200);
    let posts = bd_json["posts"].as_array().unwrap();
    assert_eq!(posts.len(), 2);
    assert_eq!(posts[1]["author"], "worker");

    // 7. GET /diff 与 POST /merge：先验证后验 allowed_paths 越界拦截（零主仓写入），再正式合入并释放租约。
    let (df_code, df_json) = json_http(addr, "GET", "/api/sessions/http-sess-1/diff?member=worker", None);
    assert_eq!(df_code, 200);
    assert_eq!(df_json["changed_files"], json!(["README.md"]));
    assert_eq!(df_json["preflight"]["can_apply"], true);

    let (deny_code, deny_json) = json_http(
        addr,
        "POST",
        "/api/sessions/http-sess-1/merge",
        Some(json!({ "member": "worker", "allowed_paths": ["src"], "release": false })),
    );
    assert_eq!(deny_code, 409);
    assert_eq!(deny_json["preflight"]["can_apply"], false);
    assert_eq!(fs::read_to_string(fx.repo.join("README.md")).unwrap(), "# Original Root Readme\n");

    let (mg_code, mg_json) = json_http(
        addr,
        "POST",
        "/api/sessions/http-sess-1/merge",
        Some(json!({ "member": "worker", "allowed_paths": ["README.md"], "release": true })),
    );
    assert_eq!(mg_code, 200);
    assert_eq!(mg_json["applied_files"], json!(["README.md"]));
    assert_eq!(mg_json["released_lease"], true);
    assert_eq!(
        fs::read_to_string(fx.repo.join("README.md")).unwrap().replace("\r\n", "\n"),
        "# Modified by mock pi\n"
    );

    // 8. 确定性优雅停机：关闭监听线程并令活跃 SSE 接收端立即收到 EOF 断开。
    server.shutdown();
    assert!(sse_rx.recv_timeout(Duration::from_secs(2)).is_err());
}

#[test]
fn cancel_endpoint_kills_live_process_tree_and_blocks_duplicate_concurrent_turns() {
    let fx = ServerTestFixture::new("cancel-tree");
    let cfg = ServerConfig { bind_addr: "127.0.0.1:0".to_string(), allow_remote: false };
    let server = start_server(fx.paths.clone(), Some(fx.repo.clone()), fx.switcher(), cfg).unwrap();
    let addr = server.local_addr();

    let (cr_code, _) = json_http(
        addr,
        "POST",
        "/api/sessions",
        Some(json!({ "session_id": "cancel-sess", "add_default_member": true })),
    );
    assert_eq!(cr_code, 201);

    let sse_rx = connect_sse_client(addr, "cancel-sess");
    let (t1_code, _) = json_http(
        addr,
        "POST",
        "/api/sessions/cancel-sess/turns",
        Some(json!({ "member": "main", "engine": "pi:slow", "prompt": "long running task" })),
    );
    assert_eq!(t1_code, 202);

    let ready_ev = recv_sse_until(&sse_rx, Duration::from_secs(25), |v| {
        v["member"] == "main" && v["event"]["type"] == "session_ready"
    });
    let native_id = ready_ev["event"]["native_session_id"].as_str().unwrap();
    let parts: Vec<&str> = native_id.split('-').collect();
    assert_eq!(parts.len(), 3, "expected slow-<pid>-<gpid>, got {native_id}");
    let child_pid: u32 = parts[1].parse().unwrap();
    let grandchild_pid: u32 = parts[2].parse().unwrap();
    assert!(is_process_alive(child_pid));
    assert!(is_process_alive(grandchild_pid));

    // 同一 `(session_id, member)` 正在运行时再次提交轮次必须返回 409 Conflict。
    let (dup_code, _) = json_http(
        addr,
        "POST",
        "/api/sessions/cancel-sess/turns",
        Some(json!({ "member": "main", "engine": "pi:default", "prompt": "duplicate turn" })),
    );
    assert_eq!(dup_code, 409);

    let (can_code, can_json) = json_http(
        addr,
        "POST",
        "/api/sessions/cancel-sess/cancel",
        Some(json!({ "member": "main" })),
    );
    assert_eq!(can_code, 200);
    assert_eq!(can_json["cancelled"], 1);

    let aborted_ev = recv_sse_until(&sse_rx, Duration::from_secs(25), |v| {
        v["member"] == "main" && v["event"]["type"] == "turn_completed"
    });
    assert_eq!(aborted_ev["event"]["status"], "aborted");
    assert!(wait_until_dead(child_pid, Duration::from_secs(3)), "child survived cancel");
    assert!(wait_until_dead(grandchild_pid, Duration::from_secs(3)), "grandchild survived cancel");

    server.shutdown();
}
