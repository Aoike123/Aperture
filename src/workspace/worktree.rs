//! WorktreeLease（独占场地）：以分离 HEAD 分配独立 Git Worktree，并安全复用 Windows Junction。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::infra::git;
use crate::infra::manifest::Manifest;
use crate::infra::paths::{
    AperturePaths, normalize_path, now_epoch_secs, strip_verbatim_prefix,
    validate_relative_subpath, validate_safe_id, write_text_file,
};
use crate::workspace::shared::{DirtyPolicy, SharedWorkspace};

static NEXT_LEASE_SEQ: AtomicU64 = AtomicU64::new(1);

/// 分配新 Worktree 租约时的可选参数。
#[derive(Debug, Clone, Default)]
pub struct AllocateOptions {
    /// 自定义租约 ID；留空时自动生成唯一编号。
    pub lease_id: Option<String>,
    /// 是否把主仓未提交的脏改动一起带入新 Worktree；留空时继承工作空间默认策略。
    pub include_dirty: Option<bool>,
}

/// 持久化保存在 `~/.aperture/worktrees/<project_id>/<lease_id>.toml` 中的租约元信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeLease {
    pub lease_id: String,
    pub project_id: String,
    pub project_root: PathBuf,
    pub worktree_dir: PathBuf,
    pub base_commit: String,
    pub base_branch: Option<String>,
    pub included_dirty: bool,
    /// 本租约挂载过的所有 Junction 相对路径（销毁租约前必须先逐个卸载）。
    pub mounted_junctions: Vec<String>,
    pub copied_paths: Vec<String>,
    pub created_at_epoch_secs: u64,
}

impl WorktreeLease {
    fn to_manifest(&self) -> Manifest {
        let mut m = Manifest::default();
        m.set_str("lease_id", &self.lease_id);
        m.set_str("project_id", &self.project_id);
        m.set_str(
            "project_root",
            strip_verbatim_prefix(&self.project_root)
                .to_string_lossy()
                .into_owned(),
        );
        m.set_str(
            "worktree_dir",
            strip_verbatim_prefix(&self.worktree_dir)
                .to_string_lossy()
                .into_owned(),
        );
        m.set_str("base_commit", &self.base_commit);
        if let Some(branch) = &self.base_branch {
            m.set_str("base_branch", branch);
        }
        m.set_bool("included_dirty", self.included_dirty);
        m.set_str_array("mounted_junctions", self.mounted_junctions.clone());
        m.set_str_array("copied_paths", self.copied_paths.clone());
        m.set_u64("created_at_epoch_secs", self.created_at_epoch_secs);
        m
    }

    fn from_manifest(m: &Manifest) -> Result<Self, String> {
        let lease_id = m.require_str("lease_id")?;
        validate_safe_id(&lease_id, "lease_id")?;
        let project_id = m.require_str("project_id")?;
        validate_safe_id(&project_id, "project_id")?;
        let project_root = strip_verbatim_prefix(Path::new(&m.require_str("project_root")?));
        let worktree_dir = strip_verbatim_prefix(Path::new(&m.require_str("worktree_dir")?));
        let base_commit = m.require_str("base_commit")?;
        let base_branch = m.get_str("base_branch").map(ToOwned::to_owned);
        let included_dirty = m.get_bool("included_dirty").unwrap_or(false);
        let mounted_junctions = m
            .get_str_array("mounted_junctions")
            .map(|s| s.to_vec())
            .unwrap_or_default();
        let copied_paths = m
            .get_str_array("copied_paths")
            .map(|s| s.to_vec())
            .unwrap_or_default();
        let created_at_epoch_secs = m.get_u64("created_at_epoch_secs").unwrap_or(0);

        Ok(Self {
            lease_id,
            project_id,
            project_root,
            worktree_dir,
            base_commit,
            base_branch,
            included_dirty,
            mounted_junctions,
            copied_paths,
            created_at_epoch_secs,
        })
    }
}

/// 分配一个继承公共依赖的独立 Worktree 租约；中途若任意一步失败会自动回滚清理。
pub fn allocate_worktree(
    paths: &AperturePaths,
    ws: &SharedWorkspace,
    opts: AllocateOptions,
) -> Result<WorktreeLease, String> {
    ws.inheritance.validate()?;
    let base_commit = git::head_commit(&ws.project_root)?;
    let base_branch = git::current_branch(&ws.project_root)?;

    let created_at = now_epoch_secs();
    let lease_id = match opts.lease_id {
        Some(id) => {
            validate_safe_id(&id, "lease_id")?;
            id
        }
        None => generate_lease_id(created_at),
    };

    let worktree_dir = strip_verbatim_prefix(&paths.worktree_dir(&ws.project_id, &lease_id));
    let meta_file = paths.worktree_meta_file(&ws.project_id, &lease_id);
    if fs::symlink_metadata(&worktree_dir).is_ok() || meta_file.exists() {
        return Err(format!("worktree lease `{lease_id}` already exists"));
    }

    git::worktree_add_detached(&ws.project_root, &worktree_dir, &base_commit)?;

    let include_dirty = opts
        .include_dirty
        .unwrap_or(ws.inheritance.default_dirty_policy == DirtyPolicy::IncludeDirty);

    let mut mounted_junctions = Vec::new();
    let result = populate_worktree(
        ws,
        &worktree_dir,
        include_dirty,
        &mut mounted_junctions,
    );

    let copied_paths = match result {
        Ok(copied) => copied,
        Err(err) => {
            rollback_worktree(&ws.project_root, &worktree_dir, &mounted_junctions);
            return Err(err);
        }
    };

    let lease = WorktreeLease {
        lease_id,
        project_id: ws.project_id.clone(),
        project_root: normalize_path(&ws.project_root),
        worktree_dir,
        base_commit,
        base_branch,
        included_dirty: include_dirty,
        mounted_junctions,
        copied_paths,
        created_at_epoch_secs: created_at,
    };

    if let Err(err) = write_text_file(&meta_file, &lease.to_manifest().to_toml()) {
        rollback_worktree(&ws.project_root, &lease.worktree_dir, &lease.mounted_junctions);
        return Err(err);
    }

    Ok(lease)
}

fn populate_worktree(
    ws: &SharedWorkspace,
    worktree_dir: &Path,
    include_dirty: bool,
    mounted_junctions: &mut Vec<String>,
) -> Result<Vec<String>, String> {
    if include_dirty {
        let patch = git::diff_head_binary(&ws.project_root)?;
        if !patch.is_empty() {
            git::apply_patch(worktree_dir, &patch)?;
        }
        let junction_rels: Vec<PathBuf> = ws
            .inheritance
            .junction_dirs
            .iter()
            .filter_map(|s| validate_relative_subpath(s).ok())
            .collect();
        for untracked in git::list_untracked_files(&ws.project_root)? {
            let rel = validate_relative_subpath(&untracked)?;
            // 若未忽略目录正好属于 Junction 复用目录，则跳过硬拷贝，留给 Junction 处理。
            if junction_rels.iter().any(|j| rel.starts_with(j)) {
                continue;
            }
            let src = ws.project_root.join(&rel);
            let dst = worktree_dir.join(&rel);
            if src.is_file() && fs::symlink_metadata(&dst).is_err() {
                copy_file_with_parents(&src, &dst)?;
            }
        }
    }

    for rel_str in &ws.inheritance.junction_dirs {
        let rel = validate_relative_subpath(rel_str)?;
        let src = strip_verbatim_prefix(&ws.project_root.join(&rel));
        let dst = strip_verbatim_prefix(&worktree_dir.join(&rel));
        if src.is_dir() && fs::symlink_metadata(&dst).is_err() {
            create_junction(&dst, &src)?;
            mounted_junctions.push(rel_str.clone());
        }
    }

    let mut copied_paths = Vec::new();
    for rel_str in &ws.inheritance.copy_paths {
        let rel = validate_relative_subpath(rel_str)?;
        let src = ws.project_root.join(&rel);
        let dst = worktree_dir.join(&rel);
        if fs::symlink_metadata(&src).is_ok() && fs::symlink_metadata(&dst).is_err() {
            copy_path_recursive(&src, &dst)?;
            copied_paths.push(rel_str.clone());
        }
    }

    Ok(copied_paths)
}

fn rollback_worktree(repo_root: &Path, worktree_dir: &Path, mounted_junctions: &[String]) {
    for rel_str in mounted_junctions {
        if let Ok(rel) = validate_relative_subpath(rel_str) {
            let _ = remove_junction_safely(&worktree_dir.join(rel));
        }
    }
    let _ = git::worktree_remove_force(repo_root, worktree_dir);
    let _ = git::worktree_prune(repo_root);
}

/// 按项目 ID 与租约 ID 读取已持久化的 `WorktreeLease` 记录。
pub fn load_lease(
    paths: &AperturePaths,
    project_id: &str,
    lease_id: &str,
) -> Result<WorktreeLease, String> {
    validate_safe_id(project_id, "project_id")?;
    validate_safe_id(lease_id, "lease_id")?;
    let file = paths.worktree_meta_file(project_id, lease_id);
    let raw = fs::read_to_string(&file)
        .map_err(|e| format!("failed to read worktree lease {}: {e}", file.display()))?;
    let manifest = Manifest::from_toml(&raw)
        .map_err(|e| format!("invalid worktree lease {}: {e}", file.display()))?;
    WorktreeLease::from_manifest(&manifest)
}

/// 列出指定项目当前所有活跃的 Worktree 租约。
pub fn list_worktrees(paths: &AperturePaths, project_id: &str) -> Result<Vec<WorktreeLease>, String> {
    validate_safe_id(project_id, "project_id")?;
    let dir = paths.worktrees_dir(project_id);
    if !dir.is_dir() {
        return Ok(Vec::new());
    }

    let mut leases = Vec::new();
    let entries = fs::read_dir(&dir)
        .map_err(|e| format!("failed to list worktrees in {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("failed to read dir entry: {e}"))?;
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) == Some("toml") {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                leases.push(load_lease(paths, project_id, stem)?);
            }
        }
    }
    leases.sort_by(|a, b| {
        a.created_at_epoch_secs
            .cmp(&b.created_at_epoch_secs)
            .then_with(|| a.lease_id.cmp(&b.lease_id))
    });
    Ok(leases)
}

/// 安全释放租约：先卸载所有 Junction，再删除 Git Worktree 并清除元数据。
pub fn release_worktree(
    paths: &AperturePaths,
    project_id: &str,
    lease_id: &str,
) -> Result<(), String> {
    let lease = load_lease(paths, project_id, lease_id)?;

    // 关键安全顺序：必须在删除 Worktree 目录前先拆掉 Junction 壳，
    // 确保主仓里的真实依赖目录（如 `node_modules`）绝不会被波及删除。
    for rel_str in &lease.mounted_junctions {
        let rel = validate_relative_subpath(rel_str)?;
        remove_junction_safely(&lease.worktree_dir.join(rel))?;
    }

    if fs::symlink_metadata(&lease.worktree_dir).is_ok() {
        git::worktree_remove_force(&lease.project_root, &lease.worktree_dir)?;
    }
    git::worktree_prune(&lease.project_root)?;

    let meta_file = paths.worktree_meta_file(project_id, lease_id);
    if meta_file.exists() {
        fs::remove_file(&meta_file)
            .map_err(|e| format!("failed to remove lease metadata {}: {e}", meta_file.display()))?;
    }
    Ok(())
}

fn generate_lease_id(epoch_secs: u64) -> String {
    let seq = NEXT_LEASE_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    format!("wt-{epoch_secs}-{pid:x}-{seq:02x}")
}

fn create_junction(link_path: &Path, target_path: &Path) -> Result<(), String> {
    let clean_link = strip_verbatim_prefix(link_path);
    let clean_target = strip_verbatim_prefix(target_path);
    if let Some(parent) = clean_link.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create junction parent {}: {e}", parent.display()))?;
    }

    #[cfg(windows)]
    {
        // Windows 下使用 `mklink /J` 创建目录联接，无需管理员权限或开发者模式即可工作。
        let output = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&clean_link)
            .arg(&clean_target)
            .output()
            .map_err(|e| format!("failed to invoke mklink /J: {e}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            return Err(format!(
                "mklink /J {} -> {} failed: {stdout} {stderr}",
                clean_link.display(),
                clean_target.display()
            ));
        }
        Ok(())
    }

    #[cfg(not(windows))]
    {
        std::os::unix::fs::symlink(&clean_target, &clean_link).map_err(|e| {
            format!(
                "symlink {} -> {} failed: {e}",
                clean_link.display(),
                clean_target.display()
            )
        })
    }
}

fn is_junction_or_symlink(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

/// 仅卸载 Junction/符号链接壳本身，绝不递归删除目标目录中的真实文件。
pub fn remove_junction_safely(link_path: &Path) -> Result<(), String> {
    let meta = match fs::symlink_metadata(link_path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(format!(
                "failed to inspect junction {}: {e}",
                link_path.display()
            ));
        }
    };

    if !is_junction_or_symlink(&meta) {
        return Err(format!(
            "refusing to delete non-junction path {}",
            link_path.display()
        ));
    }

    #[cfg(windows)]
    {
        // 在 Windows 上，对 Junction 调用 `fs::remove_dir`（底层 `RemoveDirectoryW`）
        // 只会移除联接点本身，绝不会进入原目录删文件。
        fs::remove_dir(link_path)
            .map_err(|e| format!("failed to detach junction {}: {e}", link_path.display()))
    }
    #[cfg(not(windows))]
    {
        fs::remove_file(link_path)
            .map_err(|e| format!("failed to remove symlink {}: {e}", link_path.display()))
    }
}

fn copy_file_with_parents(src: &Path, dst: &Path) -> Result<(), String> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create directory {}: {e}", parent.display()))?;
    }
    fs::copy(src, dst)
        .map_err(|e| format!("failed to copy {} -> {}: {e}", src.display(), dst.display()))?;
    Ok(())
}

fn copy_path_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(src)
        .map_err(|e| format!("failed to inspect {}: {e}", src.display()))?;
    if meta.is_file() {
        return copy_file_with_parents(src, dst);
    }
    if meta.is_dir() {
        fs::create_dir_all(dst)
            .map_err(|e| format!("failed to create dir {}: {e}", dst.display()))?;
        for entry in fs::read_dir(src)
            .map_err(|e| format!("failed to read dir {}: {e}", src.display()))?
        {
            let entry = entry.map_err(|e| format!("dir entry error: {e}"))?;
            copy_path_recursive(&entry.path(), &dst.join(entry.file_name()))?;
        }
    }
    Ok(())
}
