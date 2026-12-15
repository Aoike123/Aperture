//! M2 集成测试：验证 Worktree 回合后差异检视、`allowed_paths` 边界校验、无损冲突预检与安全合入主仓。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use aperture_core::infra::paths::{AperturePaths, normalize_path};
use aperture_core::infra::process::headless_command;
use aperture_core::workspace::SharedWorkspace;
use aperture_core::workspace::merge::{
    MergeOutcome, MergePreflight, ScopeViolation, WorktreeDiffSummary, inspect_worktree_diff,
    merge_worktree_to_root, preflight_merge, verify_allowed_paths,
};
use aperture_core::workspace::worktree::{self, AllocateOptions};

static NEXT_MERGE_TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempMergeFixture {
    root: PathBuf,
    repo: PathBuf,
    paths: AperturePaths,
}

impl TempMergeFixture {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = NEXT_MERGE_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = normalize_path(
            &std::env::temp_dir().join(format!("aperture-m2-merge-{label}-{nanos}-{seq}")),
        );
        let repo = root.join("repo");
        let home = root.join("aperture-home");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&home).unwrap();

        run_git(&repo, &["init"]);
        run_git(&repo, &["config", "user.name", "Aperture Merge Test"]);
        run_git(&repo, &["config", "user.email", "merge@aperture.local"]);

        Self {
            root,
            repo,
            paths: AperturePaths::from_root(home),
        }
    }

    fn commit_all(&self, msg: &str) {
        run_git(&self.repo, &["add", "."]);
        run_git(&self.repo, &["commit", "-m", msg]);
    }
}

impl Drop for TempMergeFixture {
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

fn read_lf(path: &Path) -> String {
    fs::read_to_string(path)
        .expect("file should be readable UTF-8")
        .replace("\r\n", "\n")
}

#[test]
fn tracked_and_untracked_merge_ignores_junction_lands_edits_and_preserves_node_modules() {
    let fx = TempMergeFixture::new("happy-junction");

    // 故意不将 `node_modules/` 与 `.env.local` 写入 `.gitignore`，
    // 验证物理路径排除确保绝不遍历 Junction 目录、也不会把未追踪的 `copied_paths` 回写覆盖主仓。
    fs::create_dir_all(fx.repo.join("src")).unwrap();
    fs::create_dir_all(fx.repo.join("assets")).unwrap();
    fs::write(fx.repo.join("src/lib.rs"), "pub fn answer() -> i32 { 1 }\n").unwrap();
    fs::write(fx.repo.join("src/legacy_unused.rs"), "pub const OLD: bool = true;\n").unwrap();
    fs::write(
        fx.repo.join("assets/logo.bin"),
        [0x89_u8, 0x50, 0x4e, 0x47, 0x00, 0x01],
    )
    .unwrap();
    fx.commit_all("initial baseline");

    fs::create_dir_all(fx.repo.join("node_modules/pkg-a")).unwrap();
    fs::write(
        fx.repo.join("node_modules/pkg-a/index.js"),
        "module.exports = 'keep-intact';\n",
    )
    .unwrap();
    fs::write(fx.repo.join(".env.local"), "API_KEY=root-secret\n").unwrap();

    let ws = SharedWorkspace::discover_or_load(&fx.paths, &fx.repo).unwrap();
    let lease = worktree::allocate_worktree(&fx.paths, &ws, AllocateOptions::default()).unwrap();
    assert_eq!(lease.mounted_junctions, vec!["node_modules".to_string()]);
    assert_eq!(lease.copied_paths, vec![".env.local".to_string()]);

    // 在 Worktree 内执行混合改动：追踪文本修改（含多字节中文以覆盖字符边界截断）、追踪删除、追踪二进制修改、未跟踪新增文件、副本配置修改。
    fs::write(
        lease.worktree_dir.join("src/lib.rs"),
        "// 回合后安全落盘校验\npub fn answer() -> i32 { 42 }\n",
    )
    .unwrap();
    fs::remove_file(lease.worktree_dir.join("src/legacy_unused.rs")).unwrap();
    fs::write(
        lease.worktree_dir.join("assets/logo.bin"),
        [0x89_u8, 0x50, 0x4e, 0x47, 0xfe, 0xff, 0x42],
    )
    .unwrap();
    fs::create_dir_all(lease.worktree_dir.join("src/feature")).unwrap();
    fs::write(
        lease.worktree_dir.join("src/feature/added.rs"),
        "pub fn greet() -> &'static str { \"ok\" }\n",
    )
    .unwrap();
    fs::write(
        lease.worktree_dir.join(".env.local"),
        "API_KEY=worker-override\n",
    )
    .unwrap();

    let summary: WorktreeDiffSummary =
        inspect_worktree_diff(&fx.paths, &ws.project_id, &lease.lease_id, 48).unwrap();
    let expected_files = vec![
        "assets/logo.bin".to_string(),
        "src/feature/added.rs".to_string(),
        "src/legacy_unused.rs".to_string(),
        "src/lib.rs".to_string(),
    ];
    assert_eq!(summary.lease_id, lease.lease_id);
    assert_eq!(summary.changed_files, expected_files);
    assert!(!summary.diff_stat.is_empty());
    assert!(summary.patch_preview.chars().count() <= 48);

    // 预检通过且绝不提前污染主仓。
    let preflight: MergePreflight =
        preflight_merge(&fx.paths, &ws.project_id, &lease.lease_id, &[]).unwrap();
    assert!(preflight.can_apply);
    assert!(preflight.violations.is_empty());
    assert!(preflight.conflicts.is_empty());
    assert_eq!(preflight.changed_files, expected_files);
    assert_eq!(
        read_lf(&fx.repo.join("src/lib.rs")),
        "pub fn answer() -> i32 { 1 }\n"
    );
    assert!(fx.repo.join("src/legacy_unused.rs").is_file());
    assert!(!fx.repo.join("src/feature/added.rs").exists());

    // 合入主仓并自动安全释放租约与 Windows Junction。
    let outcome: MergeOutcome =
        merge_worktree_to_root(&fx.paths, &ws.project_id, &lease.lease_id, &[], true).unwrap();
    assert_eq!(outcome.lease_id, lease.lease_id);
    assert_eq!(outcome.applied_files, expected_files);
    assert!(outcome.released_lease);
    assert!(!lease.worktree_dir.exists());
    assert!(
        worktree::list_worktrees(&fx.paths, &ws.project_id)
            .unwrap()
            .is_empty()
    );

    // 主仓验证：追踪更新/删除/二进制与未跟踪新增全部到位，`.env.local` 与 `node_modules` 100% 完好无损。
    assert_eq!(
        read_lf(&fx.repo.join("src/lib.rs")),
        "// 回合后安全落盘校验\npub fn answer() -> i32 { 42 }\n"
    );
    assert!(!fx.repo.join("src/legacy_unused.rs").exists());
    assert_eq!(
        fs::read(fx.repo.join("assets/logo.bin")).unwrap(),
        vec![0x89_u8, 0x50, 0x4e, 0x47, 0xfe, 0xff, 0x42]
    );
    assert_eq!(
        read_lf(&fx.repo.join("src/feature/added.rs")),
        "pub fn greet() -> &'static str { \"ok\" }\n"
    );
    assert_eq!(read_lf(&fx.repo.join(".env.local")), "API_KEY=root-secret\n");
    assert_eq!(
        read_lf(&fx.repo.join("node_modules/pkg-a/index.js")),
        "module.exports = 'keep-intact';\n"
    );
}

#[test]
fn allowed_paths_violation_caught_in_preflight_and_blocks_merge_with_zero_mutation() {
    let fx = TempMergeFixture::new("scope-violation");

    fs::create_dir_all(fx.repo.join("src/workspace")).unwrap();
    fs::write(fx.repo.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
    fs::write(
        fx.repo.join("src/workspace/mod.rs"),
        "pub const READY: bool = false;\n",
    )
    .unwrap();
    fx.commit_all("initial commit");

    let ws = SharedWorkspace::discover_or_load(&fx.paths, &fx.repo).unwrap();
    let lease = worktree::allocate_worktree(&fx.paths, &ws, AllocateOptions::default()).unwrap();

    // 同时修改允许路径 `src/workspace/mod.rs` 与两个越界路径 `Cargo.toml`、`src/workspace_shadow/leak.rs`。
    fs::write(
        lease.worktree_dir.join("src/workspace/mod.rs"),
        "pub const READY: bool = true;\n",
    )
    .unwrap();
    fs::write(
        lease.worktree_dir.join("Cargo.toml"),
        "[package]\nname = \"tampered\"\n",
    )
    .unwrap();
    fs::create_dir_all(lease.worktree_dir.join("src/workspace_shadow")).unwrap();
    fs::write(
        lease.worktree_dir.join("src/workspace_shadow/leak.rs"),
        "pub fn bad() {}\n",
    )
    .unwrap();

    let allowed = vec!["src/workspace".to_string()];
    let direct_violations: Vec<ScopeViolation> = verify_allowed_paths(
        &[
            "Cargo.toml".to_string(),
            "src/workspace/mod.rs".to_string(),
            "src/workspace_shadow/leak.rs".to_string(),
        ],
        &allowed,
    )
    .unwrap();
    assert_eq!(direct_violations.len(), 2);

    let preflight = preflight_merge(&fx.paths, &ws.project_id, &lease.lease_id, &allowed).unwrap();
    assert!(!preflight.can_apply);
    assert!(preflight.conflicts.is_empty());
    let violation_paths: Vec<&str> = preflight
        .violations
        .iter()
        .map(|v| v.path.as_str())
        .collect();
    assert_eq!(
        violation_paths,
        vec!["Cargo.toml", "src/workspace_shadow/leak.rs"]
    );

    let err = merge_worktree_to_root(&fx.paths, &ws.project_id, &lease.lease_id, &allowed, true)
        .unwrap_err();
    assert!(
        err.contains("allowed_paths") && err.contains("Cargo.toml"),
        "unexpected error: {err}"
    );

    // 主仓必须保持 100% 零改动，连允许路径也不得半途写入；租约仍保留供排查。
    assert_eq!(
        read_lf(&fx.repo.join("Cargo.toml")),
        "[package]\nname = \"demo\"\n"
    );
    assert_eq!(
        read_lf(&fx.repo.join("src/workspace/mod.rs")),
        "pub const READY: bool = false;\n"
    );
    assert!(!fx.repo.join("src/workspace_shadow").exists());
    assert!(lease.worktree_dir.is_dir());

    worktree::release_worktree(&fx.paths, &ws.project_id, &lease.lease_id).unwrap();
}

#[test]
fn concurrent_tracked_and_untracked_conflicts_in_project_root_are_blocked_without_mutation() {
    let fx = TempMergeFixture::new("concurrent-conflicts");

    fs::create_dir_all(fx.repo.join("src")).unwrap();
    fs::write(fx.repo.join("src/app.rs"), "pub fn version() -> u32 { 1 }\n").unwrap();
    fs::write(fx.repo.join("src/clean.rs"), "pub fn ok() -> bool { false }\n").unwrap();
    fx.commit_all("initial commit");

    let ws = SharedWorkspace::discover_or_load(&fx.paths, &fx.repo).unwrap();

    // 场景 A：主仓与 Worktree 并发修改同一追踪文件 `src/app.rs`。
    let lease_tracked =
        worktree::allocate_worktree(&fx.paths, &ws, AllocateOptions::default()).unwrap();
    fs::write(
        lease_tracked.worktree_dir.join("src/app.rs"),
        "pub fn version() -> u32 { 2 }\n",
    )
    .unwrap();
    fs::write(
        lease_tracked.worktree_dir.join("src/clean.rs"),
        "pub fn ok() -> bool { true }\n",
    )
    .unwrap();
    fs::write(
        lease_tracked.worktree_dir.join("notes.md"),
        "worktree note\n",
    )
    .unwrap();

    // 主仓发生并发改动。
    fs::write(fx.repo.join("src/app.rs"), "pub fn version() -> u32 { 99 }\n").unwrap();

    let preflight_a =
        preflight_merge(&fx.paths, &ws.project_id, &lease_tracked.lease_id, &[]).unwrap();
    assert!(!preflight_a.can_apply);
    assert!(preflight_a.violations.is_empty());
    assert!(
        !preflight_a.conflicts.is_empty()
            && preflight_a
                .conflicts
                .iter()
                .any(|c| c.contains("src/app.rs")),
        "expected conflict on src/app.rs, got: {:?}",
        preflight_a.conflicts
    );

    let err_a =
        merge_worktree_to_root(&fx.paths, &ws.project_id, &lease_tracked.lease_id, &[], true)
            .unwrap_err();
    assert!(err_a.contains("src/app.rs"), "unexpected error: {err_a}");

    // 主仓并发内容及其他文件均保持零改动。
    assert_eq!(
        read_lf(&fx.repo.join("src/app.rs")),
        "pub fn version() -> u32 { 99 }\n"
    );
    assert_eq!(
        read_lf(&fx.repo.join("src/clean.rs")),
        "pub fn ok() -> bool { false }\n"
    );
    assert!(!fx.repo.join("notes.md").exists());
    worktree::release_worktree(&fx.paths, &ws.project_id, &lease_tracked.lease_id).unwrap();

    // 场景 B：未跟踪文件在主仓已存在且内容不同，预检同样拦截且不覆盖主仓文件。
    fs::write(fx.repo.join("src/app.rs"), "pub fn version() -> u32 { 1 }\n").unwrap();
    let lease_untracked =
        worktree::allocate_worktree(&fx.paths, &ws, AllocateOptions::default()).unwrap();
    fs::create_dir_all(lease_untracked.worktree_dir.join("docs")).unwrap();
    fs::write(
        lease_untracked.worktree_dir.join("docs/spec.md"),
        "worktree draft\n",
    )
    .unwrap();

    fs::create_dir_all(fx.repo.join("docs")).unwrap();
    fs::write(fx.repo.join("docs/spec.md"), "concurrent root draft\n").unwrap();

    let preflight_b =
        preflight_merge(&fx.paths, &ws.project_id, &lease_untracked.lease_id, &[]).unwrap();
    assert!(!preflight_b.can_apply);
    assert!(
        preflight_b
            .conflicts
            .iter()
            .any(|c| c.contains("docs/spec.md")),
        "expected untracked conflict on docs/spec.md, got: {:?}",
        preflight_b.conflicts
    );
    assert!(
        merge_worktree_to_root(
            &fx.paths,
            &ws.project_id,
            &lease_untracked.lease_id,
            &[],
            true,
        )
        .is_err()
    );
    assert_eq!(
        read_lf(&fx.repo.join("docs/spec.md")),
        "concurrent root draft\n"
    );

    worktree::release_worktree(&fx.paths, &ws.project_id, &lease_untracked.lease_id).unwrap();
}
