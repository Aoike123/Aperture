//! M4 Studio 控制面与展台端到端集成测试：
//! 覆盖模块化离线 UI 静态资产、回环 CSRF `Origin` 防护、`PUT /api/config` 槽位热重载、
//! 额度解锁与用量账本、便携 Markdown 技能 CRUD、附加工作目录与成员移除、
//! 交付物自动发现、HTTP `206 Partial Content` 分段媒体流，以及导演红笔批注触发实时 SSE 续聊轮次。

mod support;

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aperture_core::economy::{EconomyLedger, UsageEntry};
use aperture_core::engine::event::TurnStatus;
use aperture_core::engine::switcher::{EngineKind, EngineProfile, StaticSwitcher};
use aperture_core::infra::paths::{AperturePaths, normalize_path};
use aperture_core::server::{ServerConfig, start_server};
use aperture_core::workspace::worktree;
use serde_json::{Value, json};

static NEXT_STUDIO_SEQ: AtomicU64 = AtomicU64::new(1);
const TINY_PNG_DATA_URL: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";

fn mock_cli_binary() -> PathBuf {
    support::shared_mock_cli_binary()
}

struct StudioFixture {
    root: PathBuf,
    repo: PathBuf,
    extra_dir: PathBuf,
    paths: AperturePaths,
}

impl StudioFixture {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let seq = NEXT_STUDIO_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = normalize_path(&std::env::temp_dir().join(format!("aperture-studio-{tag}-{nanos}-{seq}")));
        let repo = root.join("repo");
        let extra_dir = root.join("shared-assets");
        let home = root.join("aperture-home");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&extra_dir).unwrap();
        fs::create_dir_all(&home).unwrap();

        run_git(&repo, &["init"]);
        run_git(&repo, &["config", "user.name", "Aperture Studio Test"]);
        run_git(&repo, &["config", "user.email", "studio@aperture.local"]);
        fs::write(repo.join("README.md"), "# Studio Test Repo\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "init"]);

        Self { root, repo, extra_dir, paths: AperturePaths::from_root(home) }
    }

    fn switcher(&self) -> StaticSwitcher {
        let bin = mock_cli_binary().clone();
        let make = |engine: EngineKind| {
            let mut env = BTreeMap::new();
            env.insert("MOCK_MODE".to_string(), engine.as_str().to_string());
            EngineProfile {
                name: "default".to_string(),
                engine,
                binary: Some(bin.clone()),
                model: None,
                isolated_home: false,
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

impl Drop for StudioFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn run_git(dir: &Path, args: &[&str]) {
    let out = support::headless_cmd("git").arg("-C").arg(dir).args(args).output().unwrap();
    assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
}

fn raw_http_bytes(
    addr: SocketAddr,
    method: &str,
    target: &str,
    extra_headers: &[(&str, &str)],
    body: Option<&Value>,
) -> (u16, BTreeMap<String, String>, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).expect("connect server");
    stream.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let payload = body.map(|v| serde_json::to_vec(v).unwrap()).unwrap_or_default();

    let mut head = format!("{method} {target} HTTP/1.1\r\nHost: {addr}\r\n");
    for (k, v) in extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    if body.is_some() {
        head.push_str(&format!("Content-Type: application/json\r\nContent-Length: {}\r\n", payload.len()));
    }
    head.push_str("Connection: close\r\n\r\n");
    stream.write_all(head.as_bytes()).unwrap();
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

    let mut resp_bytes = Vec::new();
    reader.read_to_end(&mut resp_bytes).unwrap();
    (status, headers, resp_bytes)
}

fn json_req(
    addr: SocketAddr,
    method: &str,
    target: &str,
    extra_headers: &[(&str, &str)],
    body: Option<Value>,
) -> (u16, Value) {
    let (status, _headers, bytes) = raw_http_bytes(addr, method, target, extra_headers, body.as_ref());
    let parsed: Value = serde_json::from_slice(&bytes).unwrap_or_else(|e| {
        panic!("expected JSON from {method} {target}, got `{}`: {e}", String::from_utf8_lossy(&bytes))
    });
    (status, parsed)
}

fn connect_sse(addr: SocketAddr, session_id: &str) -> mpsc::Receiver<Value> {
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
    assert!(status_line.contains("200"));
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
        let mut ready = false;
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Err(e) if matches!(
                    e.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) => continue,
                Err(_) => break,
                Ok(_) => {
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    if trimmed == ": connected" && !ready {
                        ready = true;
                        let _ = ready_tx.send(());
                    } else if let Some(raw_json) = trimmed.strip_prefix("data: ") {
                        if let Ok(val) = serde_json::from_str::<Value>(raw_json) {
                            if ev_tx.send(val).is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        }
    });
    ready_rx.recv_timeout(Duration::from_secs(15)).unwrap();
    ev_rx
}

fn recv_sse_until<F: Fn(&Value) -> bool>(rx: &mpsc::Receiver<Value>, timeout: Duration, pred: F) -> Value {
    let deadline = Instant::now() + timeout;
    let mut seen = Vec::new();
    while Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(rem.min(Duration::from_millis(250))) {
            Ok(v) if pred(&v) => return v,
            Ok(v) => seen.push(v),
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    panic!("SSE event timeout; seen={seen:?}");
}

#[test]
fn studio_assets_csrf_config_hot_reload_skills_crud_and_economy_unblock() {
    let fx = StudioFixture::new("config-skills-csrf");
    let cfg = ServerConfig { bind_addr: "127.0.0.1:0".to_string(), allow_remote: false };
    let server = start_server(fx.paths.clone(), Some(fx.repo.clone()), fx.switcher(), cfg).unwrap();
    let addr = server.local_addr();

    for (route, expected_mime) in [
        ("/", "text/html"),
        ("/assets/styles.css", "text/css"),
        ("/assets/popovers.js", "application/javascript"),
        ("/assets/app.js", "application/javascript"),
        ("/assets/stage.js", "application/javascript"),
    ] {
        let (code, hdrs, bytes) = raw_http_bytes(addr, "GET", route, &[], None);
        assert_eq!(code, 200, "asset {route} failed");
        assert!(hdrs.get("content-type").unwrap().contains(expected_mime));
        let text = String::from_utf8_lossy(&bytes);
        assert!(!text.is_empty() && !text.contains("https://cdn"));
    }

    for bad_origin in ["https://evil.example.com", "http://127.0.0.1.evil.com:7700", "null"] {
        let (code, err_json) = json_req(
            addr, "POST", "/api/sessions", &[("Origin", bad_origin)],
            Some(json!({ "session_id": "csrf-blocked" })),
        );
        assert_eq!(code, 403);
        assert!(err_json["error"].as_str().unwrap().contains("CSRF"));
    }

    let loopback_origin = format!("http://127.0.0.1:{}", addr.port());
    let (ok_code, _) = json_req(
        addr, "POST", "/api/sessions", &[("Origin", &loopback_origin)],
        Some(json!({ "session_id": "studio-s1", "add_default_member": true })),
    );
    assert_eq!(ok_code, 201);

    let (put_sk, _) = json_req(
        addr, "PUT", "/api/skills/director-cut", &[],
        Some(json!({ "content": "---\nname: director-cut\n---\nCheck frame pacing.\n" })),
    );
    assert_eq!(put_sk, 200);
    let (ls_sk, ls_json) = json_req(addr, "GET", "/api/skills", &[], None);
    assert_eq!(ls_sk, 200);
    assert!(ls_json["skills"].as_array().unwrap().iter().any(|s| s["name"] == "director-cut"));
    let (get_sk, get_json) = json_req(addr, "GET", "/api/skills/director-cut", &[], None);
    assert_eq!(get_sk, 200);
    assert!(get_json["content"].as_str().unwrap().contains("Check frame pacing."));
    assert_eq!(json_req(addr, "DELETE", "/api/skills/director-cut", &[], None).0, 200);
    assert_eq!(json_req(addr, "GET", "/api/skills/director-cut", &[], None).0, 404);

    let mock_bin = mock_cli_binary().display().to_string();
    let (put_cfg, cfg_res) = json_req(
        addr, "PUT", "/api/config", &[],
        Some(json!({
            "default_order": ["codex:studio-1", "pi:default"],
            "trace_enabled": true,
            "profiles": [{
                "name": "studio-1", "engine": "codex", "binary": mock_bin,
                "model": "o3-mini", "isolated_home": true, "extra_env": { "MOCK_MODE": "codex" }
            }]
        })),
    );
    assert_eq!(put_cfg, 200);
    assert_eq!(cfg_res["ok"], true);
    let (_, st_after) = json_req(addr, "GET", "/api/status", &[], None);
    assert_eq!(st_after["default_order"][0], "codex:studio-1");

    let mut ledger = EconomyLedger::load(&fx.paths).unwrap();
    ledger
        .record_turn_outcome(
            &fx.paths,
            &UsageEntry {
                timestamp_epoch_secs: 1_800_000_000, session_id: "studio-s1".into(),
                member: "main".into(), turn_id: "t-quota".into(), slot: "codex:studio-1".into(),
                status: TurnStatus::Failed, duration_ms: 50, prompt_chars: 10,
                output_chars: 0, thinking_chars: 0,
            },
            Some("429 rate limit exceeded"),
        )
        .unwrap();

    let (clr_code, clr_json) = json_req(addr, "POST", "/api/economy/clear", &[], Some(json!({ "slot": "codex:studio-1" })));
    assert_eq!(clr_code, 200);
    assert_eq!(clr_json["cleared"], true);
    let (usg_code, usg_json) = json_req(addr, "GET", "/api/economy/usage?limit=10", &[], None);
    assert_eq!(usg_code, 200);
    assert_eq!(usg_json["entries"].as_array().unwrap().len(), 1);

    let (dir_code, dir_json) = json_req(
        addr, "POST", "/api/sessions/studio-s1/workspace-dirs", &[],
        Some(json!({ "add_dir": fx.extra_dir.display().to_string() })),
    );
    assert_eq!(dir_code, 200);
    assert_eq!(dir_json["extra_dirs"].as_array().unwrap().len(), 1);

    let (add_m, add_json) = json_req(
        addr, "POST", "/api/sessions/studio-s1/members", &[],
        Some(json!({ "name": "ephemeral", "mode": "share" })),
    );
    assert_eq!(add_m, 201);
    let lease_id = add_json["member"]["lease_id"].as_str().unwrap().to_string();

    let (rm_code, rm_json) = json_req(addr, "DELETE", "/api/sessions/studio-s1/members/ephemeral?release=true", &[], None);
    assert_eq!(rm_code, 200);
    let sess_proj = rm_json["session"]["project_id"].as_str().unwrap();
    assert!(!fx.paths.worktree_meta_file(sess_proj, &lease_id).exists());

    server.shutdown();
}

#[test]
fn m4_deliverable_byte_range_streaming_and_red_pen_live_turn_pipeline() {
    let fx = StudioFixture::new("m4-stage-stream");
    let cfg = ServerConfig { bind_addr: "127.0.0.1:0".to_string(), allow_remote: false };
    let server = start_server(fx.paths.clone(), Some(fx.repo.clone()), fx.switcher(), cfg).unwrap();
    let addr = server.local_addr();

    let (_, cr_json) = json_req(
        addr, "POST", "/api/sessions", &[],
        Some(json!({ "session_id": "m4-sess", "add_default_member": true })),
    );
    let project_id = cr_json["session"]["project_id"].as_str().unwrap().to_string();
    let (_, mb_json) = json_req(
        addr, "POST", "/api/sessions/m4-sess/members", &[],
        Some(json!({ "name": "editor", "mode": "share" })),
    );
    let lease_id = mb_json["member"]["lease_id"].as_str().unwrap();
    let lease = worktree::load_lease(&fx.paths, &project_id, lease_id).unwrap();

    let video_bytes: Vec<u8> = (0..1024u32).map(|i| (i % 251) as u8).collect();
    let video_path = lease.worktree_dir.join("deliverables/scene_01.mp4");
    fs::create_dir_all(video_path.parent().unwrap()).unwrap();
    fs::write(&video_path, &video_bytes).unwrap();

    let (dl_code, dl_json) = json_req(addr, "GET", "/api/sessions/m4-sess/deliverables", &[], None);
    assert_eq!(dl_code, 200);
    let items = dl_json["deliverables"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["member"], "editor");
    assert_eq!(items[0]["kind"], "video");
    assert_eq!(items[0]["size_bytes"], 1024);

    let file_url = "/api/sessions/m4-sess/file?member=editor&path=deliverables/scene_01.mp4";
    let (full_code, full_hdrs, full_body) = raw_http_bytes(addr, "GET", file_url, &[], None);
    assert_eq!(full_code, 200);
    assert_eq!(full_hdrs.get("accept-ranges").map(String::as_str), Some("bytes"));
    assert_eq!(full_body, video_bytes);

    let (part_code, part_hdrs, part_body) = raw_http_bytes(addr, "GET", file_url, &[("Range", "bytes=120-219")], None);
    assert_eq!(part_code, 206);
    assert_eq!(part_hdrs.get("content-range").map(String::as_str), Some("bytes 120-219/1024"));
    assert_eq!(part_body, &video_bytes[120..=219]);

    assert_eq!(raw_http_bytes(addr, "GET", file_url, &[("Range", "bytes=2048-4096")], None).0, 416);
    assert_eq!(json_req(addr, "GET", "/api/sessions/m4-sess/file?member=editor&path=../../outside.mp4", &[], None).0, 400);

    let sse_rx = connect_sse(addr, "m4-sess");
    let (ann_code, ann_json) = json_req(
        addr, "POST", "/api/sessions/m4-sess/annotations", &[],
        Some(json!({
            "member": "editor", "target_path": "deliverables/scene_01.mp4",
            "media_time_ms": 12500,
            "region_bp": { "x_bp": 1000, "y_bp": 2000, "w_bp": 4500, "h_bp": 3500 },
            "snapshot_png_base64": TINY_PNG_DATA_URL,
            "note": "Boost tungsten rim light on subject",
            "run_turn": true, "engine": "codex:default", "thinking": "high"
        })),
    );
    assert_eq!(ann_code, 201);
    assert_eq!(ann_json["turn_started"], true);
    let snap_path = PathBuf::from(ann_json["annotation"]["snapshot_file"].as_str().unwrap());
    assert!(snap_path.is_file() && snap_path.starts_with(fx.paths.root()));
    assert!(!fx.repo.join("annotations").exists());

    let added_ev = recv_sse_until(&sse_rx, Duration::from_secs(15), |v| v["kind"] == "annotation_added");
    assert_eq!(added_ev["annotation"]["seq"], 1);
    let turn_done = recv_sse_until(&sse_rx, Duration::from_secs(25), |v| {
        v["member"] == "editor" && v["event"]["type"] == "turn_completed"
    });
    assert_eq!(turn_done["event"]["status"], "completed");
    assert_eq!(turn_done["event"]["final_text"], "Codex已复核修改");

    let (ls_ann_code, ls_ann_json) = json_req(addr, "GET", "/api/sessions/m4-sess/annotations", &[], None);
    assert_eq!(ls_ann_code, 200);
    assert_eq!(ls_ann_json["annotations"].as_array().unwrap().len(), 1);

    server.shutdown();
}

#[test]
fn t3_thread_lifecycle_share_mode_autotitle_rename_delete_and_fs_dirs() {
    let fx = StudioFixture::new("t3-lifecycle");
    let cfg = ServerConfig { bind_addr: "127.0.0.1:0".to_string(), allow_remote: false };
    let server = start_server(fx.paths.clone(), Some(fx.repo.clone()), fx.switcher(), cfg).unwrap();
    let addr = server.local_addr();

    // 1. GET /api/status 暴露 default_repo_branch；GET /api/fs/dirs 支持根目录枚举与指定目录只读浏览。
    let (st_code, st_json) = json_req(addr, "GET", "/api/status", &[], None);
    assert_eq!(st_code, 200);
    assert!(st_json["default_repo_branch"].is_string());

    let (root_fs_code, root_fs_json) = json_req(addr, "GET", "/api/fs/dirs", &[], None);
    assert_eq!(root_fs_code, 200);
    assert!(!root_fs_json["entries"].as_array().unwrap().is_empty());

    let parent_param = fx.root.display().to_string().replace('\\', "/");
    let (dir_fs_code, dir_fs_json) = json_req(
        addr,
        "GET",
        &format!("/api/fs/dirs?path={parent_param}"),
        &[],
        None,
    );
    assert_eq!(dir_fs_code, 200);
    let repo_entry = dir_fs_json["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == "repo")
        .expect("repo subdir should appear in /api/fs/dirs");
    assert_eq!(repo_entry["is_git_repo"], true);

    // 2. POST /api/sessions 支持一键以 mode="share" 创建 Worktree 线程，首轮发言自动推导 title。
    let (cr_code, cr_json) = json_req(
        addr,
        "POST",
        "/api/sessions",
        &[],
        Some(json!({
            "session_id": "t3-wt-thread",
            "add_default_member": true,
            "mode": "share"
        })),
    );
    assert_eq!(cr_code, 201);
    assert_eq!(cr_json["session"]["members"][0]["name"], "main");
    assert_eq!(cr_json["session"]["members"][0]["workspace_mode"], "share");
    let project_id = cr_json["session"]["project_id"].as_str().unwrap().to_string();
    let lease_id = cr_json["session"]["members"][0]["lease_id"].as_str().unwrap().to_string();
    assert!(fx.paths.worktree_meta_file(&project_id, &lease_id).is_file());

    let sse_rx = connect_sse(addr, "t3-wt-thread");
    let (turn_code, _) = json_req(
        addr,
        "POST",
        "/api/sessions/t3-wt-thread/turns",
        &[],
        Some(json!({
            "member": "main",
            "engine": "codex:default",
            "prompt": "# 梳理当前仓库核心架构\n并给出下一步建议"
        })),
    );
    assert_eq!(turn_code, 202);
    recv_sse_until(&sse_rx, Duration::from_secs(25), |v| {
        v["member"] == "main" && v["event"]["type"] == "turn_completed"
    });

    let (det_code, det_json) = json_req(addr, "GET", "/api/sessions/t3-wt-thread", &[], None);
    assert_eq!(det_code, 200);
    assert_eq!(det_json["session"]["title"], "梳理当前仓库核心架构");
    assert!(det_json["git_branch"].is_string());
    assert!(det_json["extra_dirs"].is_array());

    // 3. PUT /api/sessions/<id> 重命名线程；DELETE /api/sessions/<id> 安全释放 Worktree 租约并删除会话。
    let (ren_code, ren_json) = json_req(
        addr,
        "PUT",
        "/api/sessions/t3-wt-thread",
        &[],
        Some(json!({ "title": "T3 架构审阅线程" })),
    );
    assert_eq!(ren_code, 200);
    assert_eq!(ren_json["session"]["title"], "T3 架构审阅线程");

    let (del_code, del_json) = json_req(addr, "DELETE", "/api/sessions/t3-wt-thread", &[], None);
    assert_eq!(del_code, 200);
    assert_eq!(del_json["deleted"], true);
    assert!(!fx.paths.worktree_meta_file(&project_id, &lease_id).exists());
    assert_eq!(json_req(addr, "GET", "/api/sessions/t3-wt-thread", &[], None).0, 404);

    // 4. POST /api/sessions 还支持 initial_members 并发多引擎线程初始化。
    let (multi_code, multi_json) = json_req(
        addr,
        "POST",
        "/api/sessions",
        &[],
        Some(json!({
            "session_id": "t3-multi",
            "title": "并行对比方案",
            "initial_members": [
                { "name": "claude_default", "mode": "share" },
                { "name": "codex_default", "mode": "share" }
            ]
        })),
    );
    assert_eq!(multi_code, 201);
    assert_eq!(multi_json["session"]["title"], "并行对比方案");
    assert_eq!(multi_json["session"]["members"].as_array().unwrap().len(), 2);
    let _ = json_req(addr, "DELETE", "/api/sessions/t3-multi", &[], None);

    server.shutdown();
}
