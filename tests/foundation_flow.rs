//! 端到端集成测试：验证公共工作空间、Worktree/Junction 安全生命周期与会话级多引擎切换。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use aperture_core::engine::launch::prepare_launch;
use aperture_core::engine::switcher::{EngineKind, RouteRequest, StaticSwitcher};
use aperture_core::infra::paths::{AperturePaths, normalize_path};
use aperture_core::infra::process::headless_command;
use aperture_core::session::{Session, WorkspaceMode};
use aperture_core::workspace::SharedWorkspace;
use aperture_core::workspace::worktree::{self, AllocateOptions};

static NEXT_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

/// 每次测试独立的临时夹具：包含一个临时 Git 主仓与独立的 `~/.aperture` 根目录。
struct TempFixture {
    root: PathBuf,
    repo: PathBuf,
    paths: AperturePaths,
}

impl TempFixture {
    fn new(name: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = NEXT_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = normalize_path(
            &std::env::temp_dir().join(format!("aperture-it-{name}-{nanos}-{seq}")),
        );
        let repo = root.join("repo");
        let home = root.join("aperture-home");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&home).unwrap();
        Self {
            root,
            repo,
            paths: AperturePaths::from_root(home),
        }
    }

    fn init_git_repo(&self) {
        run_git(&self.repo, &["init"]);
        run_git(&self.repo, &["config", "user.name", "Aperture Test"]);
        run_git(&self.repo, &["config", "user.email", "test@aperture.local"]);
    }

    fn commit_all(&self, msg: &str) {
        run_git(&self.repo, &["add", "."]);
        run_git(&self.repo, &["commit", "-m", msg]);
    }

    fn branch_list(&self) -> String {
        run_git(&self.repo, &["branch", "--list"])
    }
}

impl Drop for TempFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let output = headless_command("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("git should execute");
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn worktree_alloc_junction_copy_and_safe_release() {
    let fx = TempFixture::new("junction-release");
    fx.init_git_repo();

    fs::write(fx.repo.join(".gitignore"), "node_modules/\n.env.local\n/target/\n").unwrap();
    fs::write(fx.repo.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
    fs::write(fx.repo.join("README.md"), "# Demo\n").unwrap();
    fx.commit_all("initial commit");

    fs::create_dir_all(fx.repo.join("node_modules/demo")).unwrap();
    fs::write(
        fx.repo.join("node_modules/demo/sentinel.txt"),
        "keep-me-intact",
    )
    .unwrap();
    fs::write(fx.repo.join(".env.local"), "API_TOKEN=main\n").unwrap();

    let branches_before = fx.branch_list();
    let ws = SharedWorkspace::discover_or_load(&fx.paths, &fx.repo).unwrap();
    assert!(ws.inheritance.shared_env.contains_key("CARGO_TARGET_DIR"));
    assert!(!fx.repo.join(".aperture").exists());

    let lease = worktree::allocate_worktree(&fx.paths, &ws, AllocateOptions::default()).unwrap();
    assert!(!lease.included_dirty);
    assert_eq!(lease.mounted_junctions, vec!["node_modules".to_string()]);
    assert_eq!(lease.copied_paths, vec![".env.local".to_string()]);
    assert_eq!(fx.branch_list(), branches_before);

    // Worktree 内可通过 Junction 直接访问主仓的依赖目录。
    assert_eq!(
        fs::read_to_string(lease.worktree_dir.join("node_modules/demo/sentinel.txt")).unwrap(),
        "keep-me-intact"
    );

    // 独立拷贝的配置文件互不影响：修改 Worktree 内副本不改变主仓配置。
    fs::write(lease.worktree_dir.join(".env.local"), "API_TOKEN=worker\n").unwrap();
    assert_eq!(
        fs::read_to_string(fx.repo.join(".env.local")).unwrap(),
        "API_TOKEN=main\n"
    );

    let listed = worktree::list_worktrees(&fx.paths, &ws.project_id).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].lease_id, lease.lease_id);

    worktree::release_worktree(&fx.paths, &ws.project_id, &lease.lease_id).unwrap();
    assert!(!lease.worktree_dir.exists());
    assert!(worktree::list_worktrees(&fx.paths, &ws.project_id).unwrap().is_empty());

    // 关键断言：销毁 Worktree 与 Junction 后，主仓的真实依赖目录必须完好无损。
    assert_eq!(
        fs::read_to_string(fx.repo.join("node_modules/demo/sentinel.txt")).unwrap(),
        "keep-me-intact"
    );
}

#[test]
fn worktree_clean_head_vs_include_dirty() {
    let fx = TempFixture::new("dirty-policy");
    fx.init_git_repo();
    fs::write(fx.repo.join("tracked.txt"), "v1\n").unwrap();
    fx.commit_all("initial commit");

    fs::write(fx.repo.join("tracked.txt"), "v2-dirty\n").unwrap();
    fs::write(fx.repo.join("untracked.txt"), "new-dirty\n").unwrap();

    let ws = SharedWorkspace::discover_or_load(&fx.paths, &fx.repo).unwrap();

    // 默认策略：从干净 HEAD 拉起，不携带主仓未提交修改。
    let clean_lease =
        worktree::allocate_worktree(&fx.paths, &ws, AllocateOptions::default()).unwrap();
    assert!(!clean_lease.included_dirty);
    assert_eq!(
        fs::read_to_string(clean_lease.worktree_dir.join("tracked.txt"))
            .unwrap()
            .replace("\r\n", "\n"),
        "v1\n"
    );
    assert!(!clean_lease.worktree_dir.join("untracked.txt").exists());

    // 显式开启 `--include-dirty`：同时带入已追踪修改与未跟踪新文件。
    let dirty_lease = worktree::allocate_worktree(
        &fx.paths,
        &ws,
        AllocateOptions {
            lease_id: None,
            include_dirty: Some(true),
        },
    )
    .unwrap();
    assert!(dirty_lease.included_dirty);
    assert_eq!(
        fs::read_to_string(dirty_lease.worktree_dir.join("tracked.txt"))
            .unwrap()
            .replace("\r\n", "\n"),
        "v2-dirty\n"
    );
    assert_eq!(
        fs::read_to_string(dirty_lease.worktree_dir.join("untracked.txt"))
            .unwrap()
            .replace("\r\n", "\n"),
        "new-dirty\n"
    );

    worktree::release_worktree(&fx.paths, &ws.project_id, &clean_lease.lease_id).unwrap();
    worktree::release_worktree(&fx.paths, &ws.project_id, &dirty_lease.lease_id).unwrap();
}

#[test]
fn session_member_board_and_engine_switching_keeps_same_worktree() {
    let fx = TempFixture::new("session-switch");
    fx.init_git_repo();
    fs::write(fx.repo.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
    fs::write(fx.repo.join("main.rs"), "fn main() {}\n").unwrap();
    fx.commit_all("initial commit");

    let legacy_dir = fx.root.join("legacy-ref");
    fs::create_dir_all(&legacy_dir).unwrap();
    let mut ws = SharedWorkspace::discover_or_load(&fx.paths, &fx.repo).unwrap();
    ws.add_extra_dir(&legacy_dir).unwrap();
    ws.save(&fx.paths).unwrap();
    let ws = SharedWorkspace::discover_or_load(&fx.paths, &fx.repo).unwrap();
    assert_eq!(ws.extra_dirs, vec![legacy_dir.clone()]);
    let mut session = Session::create(&fx.paths, &ws, Some("task-01".to_string())).unwrap();

    // 通信白板归属于会话目录下，且按需懒创建（初始时磁盘上不存在）。
    let expected_board = fx.paths.session_board_file("task-01");
    assert_eq!(session.board_path(&fx.paths), expected_board);
    assert!(!expected_board.exists());

    session
        .add_member(
            &fx.paths,
            &ws,
            "worker-a",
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

    // 从磁盘重新加载会话，验证持久化无损还原。
    let mut session = Session::load(&fx.paths, "task-01").unwrap();
    let switcher = StaticSwitcher::default_tier1();

    let codex_ctx = prepare_launch(
        &fx.paths,
        &ws,
        &session,
        "worker-a",
        &switcher,
        &RouteRequest {
            preferred_engine: Some(EngineKind::Codex),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(codex_ctx.target.engine, EngineKind::Codex);
    assert_eq!(codex_ctx.native_session_id, None);
    assert_eq!(codex_ctx.extra_dirs, vec![legacy_dir.clone()]);
    assert!(codex_ctx.env.contains_key("APERTURE_EXTRA_DIRS"));
    assert_eq!(
        codex_ctx.env.get("APERTURE_ENGINE_PROFILE").map(String::as_str),
        Some("codex:default")
    );
    assert!(codex_ctx.env.contains_key("CARGO_TARGET_DIR"));
    assert_ne!(codex_ctx.work_dir, ws.project_root);

    session
        .bind_native_session(&fx.paths, "worker-a", "codex", "thr_codex_1")
        .unwrap();

    let pi_ctx = prepare_launch(
        &fx.paths,
        &ws,
        &session,
        "worker-a",
        &switcher,
        &RouteRequest {
            preferred_engine: Some(EngineKind::Pi),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(pi_ctx.target.engine, EngineKind::Pi);
    assert_eq!(pi_ctx.work_dir, codex_ctx.work_dir);
    assert_eq!(pi_ctx.board_path, expected_board);
    assert_eq!(pi_ctx.native_session_id, None);
    assert_eq!(
        pi_ctx.env.get("APERTURE_ENGINE_PROFILE").map(String::as_str),
        Some("pi:default")
    );
    assert_eq!(
        pi_ctx
            .env
            .get("PI_CODING_AGENT_SESSION_DIR")
            .map(PathBuf::from),
        Some(fx.paths.session_native_engine_dir("task-01", "pi"))
    );
    assert!(!fx.paths.accounts_dir().exists());

    let agy_ctx = prepare_launch(
        &fx.paths,
        &ws,
        &session,
        "worker-a",
        &switcher,
        &RouteRequest {
            preferred_engine: Some(EngineKind::Agy),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(agy_ctx.target.engine, EngineKind::Agy);
    assert_eq!(agy_ctx.work_dir, codex_ctx.work_dir);
    assert_eq!(agy_ctx.native_session_id, None);
    assert_eq!(
        agy_ctx.env.get("APERTURE_ENGINE_PROFILE").map(String::as_str),
        Some("agy:default")
    );

    // 切回 Codex 后应能找回之前绑定的原生会话 ID。
    let codex_resumed = prepare_launch(
        &fx.paths,
        &ws,
        &session,
        "worker-a",
        &switcher,
        &RouteRequest {
            preferred_engine: Some(EngineKind::Codex),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        codex_resumed.native_session_id.as_deref(),
        Some("thr_codex_1")
    );

    // Inherit 成员直接指向主仓目录，并与 Share 成员共享同一份会话白板路径。
    let reviewer_ctx = prepare_launch(
        &fx.paths,
        &ws,
        &session,
        "reviewer",
        &switcher,
        &RouteRequest {
            preferred_engine: Some(EngineKind::Pi),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(reviewer_ctx.work_dir, ws.project_root);
    assert_eq!(reviewer_ctx.board_path, expected_board);

    session.ensure_board_file(&fx.paths).unwrap();
    assert!(expected_board.is_file());

    session
        .remove_member(&fx.paths, "worker-a", true)
        .unwrap();
    assert!(worktree::list_worktrees(&fx.paths, &ws.project_id).unwrap().is_empty());
}

#[test]
fn non_git_and_unborn_repo_rejected_cleanly() {
    let fx = TempFixture::new("invalid-repos");
    let non_git = fx.root.join("plain-dir");
    fs::create_dir_all(&non_git).unwrap();

    let err_non_git = SharedWorkspace::discover_or_load(&fx.paths, &non_git).unwrap_err();
    assert!(
        err_non_git.contains("not inside a Git repository"),
        "unexpected error: {err_non_git}"
    );

    fx.init_git_repo();
    let ws = SharedWorkspace::discover_or_load(&fx.paths, &fx.repo).unwrap();
    let err_unborn =
        worktree::allocate_worktree(&fx.paths, &ws, AllocateOptions::default()).unwrap_err();
    assert!(
        err_unborn.contains("no valid HEAD commit"),
        "unexpected error: {err_unborn}"
    );
}
