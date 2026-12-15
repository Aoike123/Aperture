//! M4 集成测试：验证零记账多场地交付物自动发现、路径/Junction 防逃逸解析、红笔批注 PNG 落盘与续聊提示格式化。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use aperture_core::infra::paths::{AperturePaths, normalize_path, strip_verbatim_prefix};
use aperture_core::infra::process::headless_command;
use aperture_core::session::{Session, WorkspaceMode};
use aperture_core::stage::{
    DeliverableKind, NewAnnotation, NormalizedRegion, format_annotation_prompt, list_annotations,
    record_annotation, resolve_member_deliverable, scan_session_deliverables,
};
use aperture_core::workspace::SharedWorkspace;
use aperture_core::workspace::worktree::{self, AllocateOptions};

static NEXT_STAGE_SEQ: AtomicU64 = AtomicU64::new(1);

// 合法 1x1 透明 PNG 的标准 Base64 载荷（67 字节）。
const VALID_1X1_PNG_BASE64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";

struct TempStageFixture {
    root: PathBuf,
    repo: PathBuf,
    paths: AperturePaths,
}

impl TempStageFixture {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = NEXT_STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = normalize_path(
            &std::env::temp_dir().join(format!("aperture-m4-stage-{label}-{nanos}-{seq}")),
        );
        let repo = root.join("repo");
        let home = root.join("aperture-home");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&home).unwrap();

        run_git(&repo, &["init"]);
        run_git(&repo, &["config", "user.name", "Aperture Stage Test"]);
        run_git(&repo, &["config", "user.email", "stage@aperture.local"]);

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

impl Drop for TempStageFixture {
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

fn create_test_junction(link: &Path, target: &Path) {
    let clean_link = strip_verbatim_prefix(link);
    let clean_target = strip_verbatim_prefix(target);
    #[cfg(windows)]
    {
        let out = headless_command("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&clean_link)
            .arg(&clean_target)
            .output()
            .unwrap();
        assert!(out.status.success(), "mklink /J should succeed");
    }
    #[cfg(not(windows))]
    {
        std::os::unix::fs::symlink(&clean_target, &clean_link).unwrap();
    }
}

fn remove_test_junction(link: &Path) {
    #[cfg(windows)]
    {
        let _ = fs::remove_dir(link);
    }
    #[cfg(not(windows))]
    {
        let _ = fs::remove_file(link);
    }
}

#[test]
fn multi_worktree_deliverable_discovery_skips_junctions_and_non_deliverable_markdown() {
    let fx = TempStageFixture::new("discovery");

    fs::write(fx.repo.join("README.md"), "# Project Root Doc\n").unwrap();
    fs::create_dir_all(fx.repo.join("docs")).unwrap();
    fs::write(fx.repo.join("docs/internal.md"), "not under artifacts/output/deliverables\n").unwrap();
    fs::create_dir_all(fx.repo.join("artifacts")).unwrap();
    fs::write(fx.repo.join("artifacts/storyboard.md"), "# Shot List\n").unwrap();
    fs::create_dir_all(fx.repo.join("renders")).unwrap();
    fs::write(fx.repo.join("renders/master.mp4"), b"fake-mp4-bytes").unwrap();
    fx.commit_all("initial commit");

    // 放入会被跳过的重型目录（含挂载为 Windows Junction 的 `node_modules`）。
    fs::create_dir_all(fx.repo.join("node_modules/ui-kit")).unwrap();
    fs::write(fx.repo.join("node_modules/ui-kit/banner.png"), b"ignored-dep-png").unwrap();
    fs::create_dir_all(fx.repo.join("target/debug")).unwrap();
    fs::write(fx.repo.join("target/debug/report.html"), b"<html>ignored</html>").unwrap();

    let ws = SharedWorkspace::discover_or_load(&fx.paths, &fx.repo).unwrap();
    let mut session = Session::create(&fx.paths, &ws, Some("stage-01".to_string())).unwrap();
    session
        .add_member(&fx.paths, &ws, "main", WorkspaceMode::Inherit, AllocateOptions::default())
        .unwrap();
    let share_lease_id = session
        .add_member(&fx.paths, &ws, "vfx", WorkspaceMode::Share, AllocateOptions::default())
        .unwrap()
        .lease_id
        .clone()
        .unwrap();

    let vfx_lease = worktree::load_lease(&fx.paths, &ws.project_id, &share_lease_id).unwrap();
    assert_eq!(vfx_lease.mounted_junctions, vec!["node_modules".to_string()]);

    // 在 `vfx` 的独立 Worktree 中产出新的视频、音频、图片、HTML 与 PDF。
    fs::create_dir_all(vfx_lease.worktree_dir.join("output")).unwrap();
    fs::write(vfx_lease.worktree_dir.join("output/cut.webm"), b"webm-stream").unwrap();
    fs::write(vfx_lease.worktree_dir.join("output/bgm.wav"), b"RIFF-wav").unwrap();
    fs::create_dir_all(vfx_lease.worktree_dir.join("deliverables")).unwrap();
    fs::write(vfx_lease.worktree_dir.join("deliverables/frame.png"), b"\x89PNG\r\n\x1a\n1234").unwrap();
    fs::write(vfx_lease.worktree_dir.join("deliverables/interactive.html"), b"<!doctype html>").unwrap();
    fs::write(vfx_lease.worktree_dir.join("deliverables/deck.pdf"), b"%PDF-1.7").unwrap();

    let discovered = scan_session_deliverables(&fx.paths, &session).unwrap();

    // 决不能混入 `node_modules`、`target`、顶层 `README.md` 或 `docs/internal.md`。
    assert!(
        !discovered
            .iter()
            .any(|d| d.rel_path.contains("node_modules")
                || d.rel_path.contains("target")
                || d.rel_path == "README.md"
                || d.rel_path == "docs/internal.md"),
        "unexpected non-deliverable entries: {discovered:?}"
    );

    let find = |member: &str, rel: &str| {
        discovered
            .iter()
            .find(|d| d.member == member && d.rel_path == rel)
            .unwrap_or_else(|| panic!("missing deliverable {member}:{rel} in {discovered:?}"))
    };

    let main_mp4 = find("main", "renders/master.mp4");
    assert_eq!(main_mp4.workspace_mode, WorkspaceMode::Inherit);
    assert_eq!(main_mp4.lease_id, None);
    assert_eq!(main_mp4.kind, DeliverableKind::Video);
    assert_eq!(main_mp4.mime_type, "video/mp4");
    assert_eq!(main_mp4.size_bytes, 14);

    let main_doc = find("main", "artifacts/storyboard.md");
    assert_eq!(main_doc.kind, DeliverableKind::Document);
    assert_eq!(main_doc.mime_type, "text/markdown");

    let vfx_webm = find("vfx", "output/cut.webm");
    assert_eq!(vfx_webm.workspace_mode, WorkspaceMode::Share);
    assert_eq!(vfx_webm.lease_id.as_deref(), Some(share_lease_id.as_str()));
    assert_eq!(vfx_webm.kind, DeliverableKind::Video);
    assert_eq!(vfx_webm.mime_type, "video/webm");

    assert_eq!(find("vfx", "output/bgm.wav").kind, DeliverableKind::Audio);
    assert_eq!(find("vfx", "deliverables/frame.png").kind, DeliverableKind::Image);
    assert_eq!(find("vfx", "deliverables/interactive.html").kind, DeliverableKind::Html);
    assert_eq!(find("vfx", "deliverables/deck.pdf").kind, DeliverableKind::Document);

    // 释放 Share 租约后再次扫描不应报错崩溃，仍能稳定返回主仓成员的交付物。
    worktree::release_worktree(&fx.paths, &ws.project_id, &share_lease_id).unwrap();
    let after_release = scan_session_deliverables(&fx.paths, &session).unwrap();
    assert!(after_release.iter().all(|d| d.member == "main"));
    assert_eq!(after_release.len(), 2);
}

#[test]
fn resolve_member_deliverable_blocks_path_traversal_git_and_junction_escapes() {
    let fx = TempStageFixture::new("security");

    fs::create_dir_all(fx.repo.join("renders")).unwrap();
    fs::write(fx.repo.join("renders/shot.png"), b"\x89PNG\r\n\x1a\nok").unwrap();
    fx.commit_all("initial commit");

    fs::create_dir_all(fx.repo.join("node_modules/pkg")).unwrap();
    fs::write(fx.repo.join("node_modules/pkg/asset.png"), b"dep").unwrap();

    let outside = fx.root.join("outside-secret");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("secret.png"), b"top-secret").unwrap();

    let ws = SharedWorkspace::discover_or_load(&fx.paths, &fx.repo).unwrap();
    let mut session = Session::create(&fx.paths, &ws, Some("sec-01".to_string())).unwrap();
    let lease_id = session
        .add_member(&fx.paths, &ws, "worker", WorkspaceMode::Share, AllocateOptions::default())
        .unwrap()
        .lease_id
        .clone()
        .unwrap();
    let lease = worktree::load_lease(&fx.paths, &ws.project_id, &lease_id).unwrap();

    // 正常文件解析通过。
    let resolved =
        resolve_member_deliverable(&fx.paths, &session, "worker", "renders\\shot.png").unwrap();
    assert_eq!(resolved.mime_type, "image/png");
    assert_eq!(resolved.size_bytes, 10);
    assert!(resolved.abs_path.starts_with(&lease.worktree_dir));

    // 越界相对路径、`.git` 内部文件与挂载的 `node_modules` 均被拒绝。
    assert!(resolve_member_deliverable(&fx.paths, &session, "worker", "../outside-secret/secret.png").is_err());
    assert!(resolve_member_deliverable(&fx.paths, &session, "worker", ".git").is_err());
    assert!(resolve_member_deliverable(&fx.paths, &session, "worker", "node_modules/pkg/asset.png").is_err());
    assert!(resolve_member_deliverable(&fx.paths, &session, "ghost", "renders/shot.png").is_err());

    // 即便工作区内出现未登记在 `mounted_junctions` 的外部联接点，canonicalize 根边界校验也必须拦截逃逸。
    let rogue_link = lease.worktree_dir.join("rogue_escape");
    create_test_junction(&rogue_link, &outside);
    let escape_res =
        resolve_member_deliverable(&fx.paths, &session, "worker", "rogue_escape/secret.png");
    remove_test_junction(&rogue_link);
    assert!(
        escape_res.is_err(),
        "expected symlink/junction escape outside worktree to fail"
    );

    worktree::release_worktree(&fx.paths, &ws.project_id, &lease_id).unwrap();
}

#[test]
fn red_pen_annotation_decodes_png_outside_repo_and_formats_continuation_prompt() {
    let fx = TempStageFixture::new("annotations");
    fs::write(fx.repo.join("README.md"), "# Clean Repo\n").unwrap();
    fx.commit_all("initial commit");

    // 懒读取：无批注时既不报错也不创建 `annotations` 目录。
    assert!(list_annotations(&fx.paths, "sess-stage").unwrap().is_empty());
    assert!(!fx.paths.session_dir("sess-stage").join("annotations").exists());

    let data_url = format!("data:image/png;base64,{VALID_1X1_PNG_BASE64}");
    let ann1 = record_annotation(
        &fx.paths,
        "sess-stage",
        NewAnnotation {
            member: "vfx".to_string(),
            target_path: "output\\final_cut.mp4".to_string(),
            media_time_ms: Some(83_450),
            line_number: Some(42),
            region_bp: Some(NormalizedRegion {
                x_bp: 1250,
                y_bp: 2500,
                w_bp: 5000,
                h_bp: 3750,
            }),
            snapshot_png_base64: Some(data_url),
            note: "Tighten keylight contrast on subject face.".to_string(),
        },
    )
    .unwrap();

    assert_eq!(ann1.seq, 1);
    assert_eq!(ann1.target_path, "output/final_cut.mp4");
    let snap_path = ann1.snapshot_file.as_ref().expect("snapshot PNG should be saved");
    assert!(snap_path.starts_with(fx.paths.session_dir("sess-stage").join("annotations")));
    assert!(snap_path.ends_with("frame-1.png"));
    assert!(fs::read(snap_path).unwrap().starts_with(b"\x89PNG\r\n\x1a\n"));

    // 业务 Git 主仓必须保持 100% 干净零侵入。
    assert_eq!(run_git(&fx.repo, &["status", "--porcelain"]).trim(), "");

    let ann2 = record_annotation(
        &fx.paths,
        "sess-stage",
        NewAnnotation {
            member: "vfx".to_string(),
            target_path: "src/shader.wgsl".to_string(),
            media_time_ms: None,
            line_number: Some(18),
            region_bp: None,
            snapshot_png_base64: None,
            note: "Avoid redundant texture sample in inner loop.".to_string(),
        },
    )
    .unwrap();
    assert_eq!(ann2.seq, 2);
    assert!(ann2.snapshot_file.is_none());

    let listed = list_annotations(&fx.paths, "sess-stage").unwrap();
    assert_eq!(listed, vec![ann1.clone(), ann2]);

    // 非法输入校验：非 PNG 数据、越界基点、空批注均应报错拒绝。
    assert!(
        record_annotation(
            &fx.paths,
            "sess-stage",
            NewAnnotation {
                member: "vfx".to_string(),
                target_path: "output/final_cut.mp4".to_string(),
                snapshot_png_base64: Some("aGVsbG8=".to_string()),
                note: "bad png".to_string(),
                ..Default::default()
            },
        )
        .is_err()
    );
    assert!(
        record_annotation(
            &fx.paths,
            "sess-stage",
            NewAnnotation {
                member: "vfx".to_string(),
                target_path: "output/final_cut.mp4".to_string(),
                region_bp: Some(NormalizedRegion {
                    x_bp: 0,
                    y_bp: 0,
                    w_bp: 12_000,
                    h_bp: 500,
                }),
                note: "out of bounds".to_string(),
                ..Default::default()
            },
        )
        .is_err()
    );

    let prompt = format_annotation_prompt(&ann1);
    assert!(prompt.contains("@vfx"));
    assert!(prompt.contains("output/final_cut.mp4"));
    assert!(prompt.contains("01:23.450"));
    assert!(prompt.contains("L42"));
    assert!(prompt.contains("x=12.5%, y=25.0%, w=50.0%, h=37.5%"));
    assert!(prompt.contains(&snap_path.display().to_string()));
    assert!(prompt.contains("Tighten keylight contrast on subject face."));
}
