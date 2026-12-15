//! 极薄的确定性 Git 命令封装（直接调用 `git` 进程，绝不经过 Shell 拼接参数）。

use std::ffi::OsStr;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

use crate::infra::paths::{normalize_path, strip_verbatim_prefix};
use crate::infra::process::headless_command;

fn run_git_raw<I, S>(dir: &Path, args: I) -> Result<Output, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let clean_dir = strip_verbatim_prefix(dir);
    headless_command("git")
        .arg("-C")
        .arg(&clean_dir)
        .args(args)
        .output()
        .map_err(|e| format!("failed to execute git in {}: {e}", clean_dir.display()))
}

fn run_git_ok<I, S>(dir: &Path, args: I, context: &str) -> Result<Vec<u8>, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let output = run_git_raw(dir, args)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(format!("{context}: {stderr}"));
    }
    Ok(output.stdout)
}

/// 探测包含 `dir` 的 Git 仓库根目录路径。
pub fn repo_root(dir: &Path) -> Result<PathBuf, String> {
    if !dir.exists() {
        return Err(format!("directory does not exist: {}", dir.display()));
    }
    let stdout = run_git_ok(
        dir,
        ["rev-parse", "--show-toplevel"],
        &format!("`{}` is not inside a Git repository", dir.display()),
    )?;
    let raw = String::from_utf8(stdout)
        .map_err(|e| format!("git rev-parse output is not valid UTF-8: {e}"))?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("git rev-parse returned an empty repository root".to_string());
    }
    Ok(normalize_path(Path::new(trimmed)))
}

/// 获取 `HEAD` 对应的完整提交哈希；若仓库尚无任何提交则返回清晰报错。
pub fn head_commit(repo_dir: &Path) -> Result<String, String> {
    let output = run_git_raw(repo_dir, ["rev-parse", "--verify", "HEAD"])?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(format!(
            "repository `{}` has no valid HEAD commit yet (make an initial commit first): {stderr}",
            repo_dir.display()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// 查询当前所在分支名；若处于游离 HEAD（detached）状态则返回 `None`。
pub fn current_branch(repo_dir: &Path) -> Result<Option<String>, String> {
    let output = run_git_raw(repo_dir, ["symbolic-ref", "--short", "-q", "HEAD"])?;
    if output.status.success() {
        let branch = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if branch.is_empty() {
            Ok(None)
        } else {
            Ok(Some(branch))
        }
    } else if output.status.code() == Some(1) {
        // 退出码 1 表示当前处于 detached HEAD，属于正常情况。
        Ok(None)
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(format!("failed to query current branch: {stderr}"))
    }
}

/// 判断主工作区是否存在未提交改动（含已暂存、未暂存或未跟踪文件）。
pub fn is_dirty(repo_dir: &Path) -> Result<bool, String> {
    let stdout = run_git_ok(repo_dir, ["status", "--porcelain"], "git status failed")?;
    Ok(!stdout.is_empty())
}

/// 读取当前工作区简明变更清单（`git status --short`），用于跨引擎交接时感知未提交文件状态。
pub fn status_short(repo_dir: &Path) -> Result<String, String> {
    let stdout = run_git_ok(
        repo_dir,
        ["status", "--short"],
        "git status --short failed",
    )?;
    Ok(String::from_utf8_lossy(&stdout).trim().to_string())
}

/// 读取相对 `HEAD` 的改动统计（`git diff --stat HEAD`），供跨引擎交接展示已修改范围。
pub fn diff_stat(repo_dir: &Path) -> Result<String, String> {
    let stdout = run_git_ok(
        repo_dir,
        ["diff", "--stat", "HEAD"],
        "git diff --stat HEAD failed",
    )?;
    Ok(String::from_utf8_lossy(&stdout).trim().to_string())
}

/// 生成主工作区相对 `HEAD` 的二进制补丁（覆盖已追踪文件的已暂存与未暂存修改）。
pub fn diff_head_binary(repo_dir: &Path) -> Result<Vec<u8>, String> {
    run_git_ok(repo_dir, ["diff", "--binary", "HEAD"], "git diff HEAD failed")
}

/// 通过标准输入把二进制补丁应用到指定 Worktree 目录。
pub fn apply_patch(worktree_dir: &Path, patch: &[u8]) -> Result<(), String> {
    if patch.is_empty() {
        return Ok(());
    }
    let clean_dir = strip_verbatim_prefix(worktree_dir);
    let mut child = headless_command("git")
        .arg("-C")
        .arg(&clean_dir)
        .args(["apply", "--allow-empty", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn git apply in {}: {e}", clean_dir.display()))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(patch)
            .map_err(|e| format!("failed to write patch to git apply stdin: {e}"))?;
    }

    let output = child
        .wait_with_output()
        .map_err(|e| format!("failed while waiting for git apply: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(format!("git apply failed: {stderr}"));
    }
    Ok(())
}

/// 列出主仓中未跟踪且未被 `.gitignore` 忽略的文件路径（以 `\0` 分隔以防特殊文件名）。
pub fn list_untracked_files(repo_dir: &Path) -> Result<Vec<String>, String> {
    let stdout = run_git_ok(
        repo_dir,
        ["ls-files", "--others", "--exclude-standard", "-z"],
        "git ls-files failed",
    )?;
    let mut files = Vec::new();
    for entry in stdout.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        let rel = String::from_utf8(entry.to_vec())
            .map_err(|e| format!("non-UTF-8 untracked path from git: {e}"))?;
        files.push(rel);
    }
    Ok(files)
}

/// 以分离 HEAD（`--detach`）模式拉出一个独立 Git Worktree，避免污染主仓分支列表。
pub fn worktree_add_detached(
    repo_dir: &Path,
    worktree_dir: &Path,
    commit: &str,
) -> Result<(), String> {
    let clean_repo = strip_verbatim_prefix(repo_dir);
    let clean_wt = strip_verbatim_prefix(worktree_dir);
    if let Some(parent) = clean_wt.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create parent {}: {e}", parent.display()))?;
    }

    let output = headless_command("git")
        .arg("-C")
        .arg(&clean_repo)
        .args(["worktree", "add", "--detach"])
        .arg(&clean_wt)
        .arg(commit)
        .output()
        .map_err(|e| format!("failed to execute git worktree add: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(format!(
            "git worktree add --detach {} failed: {stderr}",
            clean_wt.display()
        ));
    }
    Ok(())
}

/// 强制移除 Git Worktree 并从主仓解除登记（调用前必须先卸载所有 Junction）。
pub fn worktree_remove_force(repo_dir: &Path, worktree_dir: &Path) -> Result<(), String> {
    let clean_repo = strip_verbatim_prefix(repo_dir);
    let clean_wt = strip_verbatim_prefix(worktree_dir);
    let output = headless_command("git")
        .arg("-C")
        .arg(&clean_repo)
        .args(["worktree", "remove", "--force"])
        .arg(&clean_wt)
        .output()
        .map_err(|e| format!("failed to execute git worktree remove: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(format!(
            "git worktree remove --force {} failed: {stderr}",
            clean_wt.display()
        ));
    }
    Ok(())
}

/// 清理主仓中残留的无效 worktree 管理记录。
pub fn worktree_prune(repo_dir: &Path) -> Result<(), String> {
    run_git_ok(repo_dir, ["worktree", "prune"], "git worktree prune failed")?;
    Ok(())
}
