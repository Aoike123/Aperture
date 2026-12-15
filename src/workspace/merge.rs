//! Worktree 回合后差异检视、`allowed_paths` 边界核验、无损冲突预检与安全合入主仓。

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path};
use std::process::{Output, Stdio};

use serde::{Deserialize, Serialize};

use crate::infra::paths::{AperturePaths, strip_verbatim_prefix, validate_relative_subpath};
use crate::infra::process::headless_command;
use crate::workspace::worktree::{self, WorktreeLease};

/// Worktree 相对基线提交（`base_commit`）的变更摘要与补丁预览。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeDiffSummary {
    pub lease_id: String,
    pub changed_files: Vec<String>,
    pub diff_stat: String,
    pub patch_preview: String,
}

/// 回合后检出的单条路径越界记录（不设运行中阻塞锁，统一在合入前做确定性审计）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeViolation {
    pub path: String,
    pub reason: String,
}

/// 合入主仓前的无损预检结果：零修改探测作用域越界、二进制补丁冲突与未跟踪文件冲突。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergePreflight {
    pub lease_id: String,
    pub changed_files: Vec<String>,
    pub violations: Vec<ScopeViolation>,
    pub conflicts: Vec<String>,
    pub can_apply: bool,
}

/// 将 Worktree 改动安全合入 `project_root` 后的执行结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeOutcome {
    pub lease_id: String,
    pub applied_files: Vec<String>,
    pub released_lease: bool,
}

struct CollectedChanges {
    tracked_files: BTreeSet<String>,
    untracked_files: BTreeSet<String>,
    changed_files: Vec<String>,
    tracked_patch: Vec<u8>,
}

/// 检视指定 Worktree 租约相对 `base_commit` 的追踪改动与未跟踪新增文件，
/// 严格排除挂载的 Junction 目录（绝不递归扫描 `node_modules`/`.venv`）及未追踪的 `copied_paths`。
pub fn inspect_worktree_diff(
    paths: &AperturePaths,
    project_id: &str,
    lease_id: &str,
    max_patch_chars: usize,
) -> Result<WorktreeDiffSummary, String> {
    let lease = worktree::load_lease(paths, project_id, lease_id)?;
    let (changes, junction_prefixes) = collect_worktree_changes(&lease)?;

    let mut stat_args: Vec<String> = ["-c", "core.quotepath=false", "diff", "--stat", "--no-renames"]
        .into_iter()
        .map(String::from)
        .collect();
    stat_args.push(lease.base_commit.clone());
    append_diff_pathspecs(&mut stat_args, &junction_prefixes);
    let stat_bytes = run_git_ok(&lease.worktree_dir, &stat_args, "git diff --stat failed")?;
    let diff_stat = String::from_utf8_lossy(&stat_bytes).trim().to_string();
    let patch_preview =
        truncate_on_char_boundary(&String::from_utf8_lossy(&changes.tracked_patch), max_patch_chars);

    Ok(WorktreeDiffSummary {
        lease_id: lease.lease_id,
        changed_files: changes.changed_files,
        diff_stat,
        patch_preview,
    })
}

/// 校验变更文件列表是否全部落在 `allowed_prefixes` 允许的文件或目录前缀之内；空切片表示全部允许。
pub fn verify_allowed_paths(
    changed_files: &[String],
    allowed_prefixes: &[String],
) -> Result<Vec<ScopeViolation>, String> {
    if allowed_prefixes.is_empty() {
        return Ok(Vec::new());
    }
    let normalized_prefixes = normalize_list(allowed_prefixes)?;
    let allowed_desc = normalized_prefixes.join(", ");

    let mut violations = Vec::new();
    for raw_file in changed_files {
        let normalized_file = match normalize_rel_subpath(raw_file) {
            Ok(clean) => clean,
            Err(reason) => {
                violations.push(ScopeViolation { path: raw_file.clone(), reason });
                continue;
            }
        };
        if !is_under_any(&normalized_file, &normalized_prefixes) {
            violations.push(ScopeViolation {
                path: normalized_file.clone(),
                reason: format!("path `{normalized_file}` is outside allowed_paths [{allowed_desc}]"),
            });
        }
    }
    Ok(violations)
}

/// 对 `project_root` 执行零落盘修改的合入预检：
/// 同时核验 `allowed_paths` 边界、`git apply --check --binary` 追踪补丁兼容性及未跟踪文件冲突。
pub fn preflight_merge(
    paths: &AperturePaths,
    project_id: &str,
    lease_id: &str,
    allowed_prefixes: &[String],
) -> Result<MergePreflight, String> {
    Ok(prepare_preflight(paths, project_id, lease_id, allowed_prefixes)?.2)
}

/// 先执行无损 `preflight_merge`；若存在任何越界或冲突则拒绝合入并保持 `project_root` 零改动；
/// 通过预检后将二进制追踪补丁与新增未跟踪文件落地到 `project_root`，并按需安全卸载释放 Worktree。
pub fn merge_worktree_to_root(
    paths: &AperturePaths,
    project_id: &str,
    lease_id: &str,
    allowed_prefixes: &[String],
    release_after_merge: bool,
) -> Result<MergeOutcome, String> {
    let (lease, changes, preflight) =
        prepare_preflight(paths, project_id, lease_id, allowed_prefixes)?;

    if !preflight.can_apply {
        let mut reasons = Vec::new();
        if !preflight.violations.is_empty() {
            let items: Vec<String> = preflight
                .violations
                .iter()
                .map(|v| format!("{} ({})", v.path, v.reason))
                .collect();
            reasons.push(format!("allowed_paths violations: {}", items.join("; ")));
        }
        if !preflight.conflicts.is_empty() {
            reasons.push(format!("merge conflicts: {}", preflight.conflicts.join("; ")));
        }
        return Err(format!(
            "cannot merge worktree lease `{}`: {}",
            preflight.lease_id,
            reasons.join(" | ")
        ));
    }

    if !changes.tracked_patch.is_empty() {
        let output = run_git_apply_with_stdin(
            &lease.project_root,
            &["apply", "--binary", "--whitespace=nowarn", "-"],
            &changes.tracked_patch,
        )?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(format!(
                "git apply --binary failed in {}: {stderr}",
                lease.project_root.display()
            ));
        }
    }

    for rel in &changes.untracked_files {
        let rel_path = validate_relative_subpath(rel)?;
        let src = lease.worktree_dir.join(&rel_path);
        let dst = lease.project_root.join(&rel_path);
        if dst.is_file() {
            let src_bytes = fs::read(&src)
                .map_err(|e| format!("failed to read worktree file {}: {e}", src.display()))?;
            let dst_bytes = fs::read(&dst)
                .map_err(|e| format!("failed to read project file {}: {e}", dst.display()))?;
            if src_bytes == dst_bytes {
                continue;
            }
        }
        copy_file_with_parents(&src, &dst)?;
    }

    if release_after_merge {
        worktree::release_worktree(paths, project_id, lease_id)?;
    }

    Ok(MergeOutcome {
        lease_id: preflight.lease_id,
        applied_files: preflight.changed_files,
        released_lease: release_after_merge,
    })
}

fn prepare_preflight(
    paths: &AperturePaths,
    project_id: &str,
    lease_id: &str,
    allowed_prefixes: &[String],
) -> Result<(WorktreeLease, CollectedChanges, MergePreflight), String> {
    let lease = worktree::load_lease(paths, project_id, lease_id)?;
    if !lease.project_root.is_dir() {
        return Err(format!(
            "project_root directory does not exist: {}",
            lease.project_root.display()
        ));
    }

    let (changes, _junction_prefixes) = collect_worktree_changes(&lease)?;
    let violations = verify_allowed_paths(&changes.changed_files, allowed_prefixes)?;

    let mut conflicts = Vec::new();
    if !changes.tracked_patch.is_empty() {
        let output = run_git_apply_with_stdin(
            &lease.project_root,
            &["apply", "--check", "--binary", "--whitespace=nowarn", "-"],
            &changes.tracked_patch,
        )?;
        if !output.status.success() {
            conflicts.extend(parse_git_apply_conflicts(&String::from_utf8_lossy(&output.stderr)));
        }
    }
    check_untracked_conflicts(&lease, &changes, &mut conflicts)?;

    let can_apply = violations.is_empty() && conflicts.is_empty();
    let preflight = MergePreflight {
        lease_id: lease.lease_id.clone(),
        changed_files: changes.changed_files.clone(),
        violations,
        conflicts,
        can_apply,
    };
    Ok((lease, changes, preflight))
}

fn collect_worktree_changes(lease: &WorktreeLease) -> Result<(CollectedChanges, Vec<String>), String> {
    if !lease.worktree_dir.is_dir() {
        return Err(format!(
            "worktree directory does not exist: {}",
            lease.worktree_dir.display()
        ));
    }
    let base_commit = lease.base_commit.trim();
    if base_commit.is_empty() || base_commit.starts_with('-') {
        return Err(format!("invalid base_commit `{}` in lease `{}`", lease.base_commit, lease.lease_id));
    }

    let junction_prefixes = normalize_list(&lease.mounted_junctions)?;
    let copied_prefixes = normalize_list(&lease.copied_paths)?;

    let mut name_args: Vec<String> = ["diff", "--name-only", "-z", "--no-renames"]
        .into_iter()
        .map(String::from)
        .collect();
    name_args.push(base_commit.to_string());
    append_diff_pathspecs(&mut name_args, &junction_prefixes);
    let name_bytes = run_git_ok(&lease.worktree_dir, &name_args, "git diff --name-only failed")?;

    let mut tracked_files = BTreeSet::new();
    for raw in parse_nul_paths(&name_bytes, "git diff --name-only")? {
        let norm = normalize_rel_subpath(&raw)?;
        if !is_under_any(&norm, &junction_prefixes) {
            tracked_files.insert(norm);
        }
    }

    let mut ls_args: Vec<String> = ["ls-files", "--others", "--exclude-standard", "-z"]
        .into_iter()
        .map(String::from)
        .collect();
    if !junction_prefixes.is_empty() {
        append_diff_pathspecs(&mut ls_args, &junction_prefixes);
    }
    let untracked_bytes = run_git_ok(&lease.worktree_dir, &ls_args, "git ls-files failed")?;

    let mut untracked_files = BTreeSet::new();
    for raw in parse_nul_paths(&untracked_bytes, "git ls-files")? {
        let norm = normalize_rel_subpath(&raw)?;
        if !is_under_any(&norm, &junction_prefixes) && !is_under_any(&norm, &copied_prefixes) {
            untracked_files.insert(norm);
        }
    }

    let tracked_patch = if tracked_files.is_empty() {
        Vec::new()
    } else {
        let mut patch_args: Vec<String> =
            ["-c", "core.quotepath=false", "diff", "--binary", "--no-renames"]
                .into_iter()
                .map(String::from)
                .collect();
        patch_args.push(base_commit.to_string());
        append_diff_pathspecs(&mut patch_args, &junction_prefixes);
        run_git_ok(&lease.worktree_dir, &patch_args, "git diff --binary failed")?
    };

    let changed_files: Vec<String> = tracked_files
        .iter()
        .chain(untracked_files.iter())
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    Ok((
        CollectedChanges {
            tracked_files,
            untracked_files,
            changed_files,
            tracked_patch,
        },
        junction_prefixes,
    ))
}

fn check_untracked_conflicts(
    lease: &WorktreeLease,
    changes: &CollectedChanges,
    conflicts: &mut Vec<String>,
) -> Result<(), String> {
    for rel in &changes.untracked_files {
        let rel_path = validate_relative_subpath(rel)?;
        let wt_file = lease.worktree_dir.join(&rel_path);
        let wt_meta = fs::symlink_metadata(&wt_file)
            .map_err(|e| format!("failed to inspect worktree file {}: {e}", wt_file.display()))?;
        if is_reparse_or_symlink(&wt_meta) || !wt_meta.is_file() {
            conflicts.push(format!("{rel}: untracked entry is not a regular file"));
            continue;
        }
        if changes.tracked_files.contains(rel) {
            continue;
        }

        let mut parent_blocked = false;
        for anc in rel_path.ancestors().skip(1) {
            if anc.as_os_str().is_empty() {
                break;
            }
            if let Ok(anc_meta) = fs::symlink_metadata(lease.project_root.join(anc))
                && (is_reparse_or_symlink(&anc_meta) || !anc_meta.is_dir())
            {
                conflicts.push(format!(
                    "{rel}: parent path `{}` exists as non-directory in project_root",
                    anc.to_string_lossy().replace('\\', "/")
                ));
                parent_blocked = true;
                break;
            }
        }
        if parent_blocked {
            continue;
        }

        let root_file = lease.project_root.join(&rel_path);
        match fs::symlink_metadata(&root_file) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("failed to inspect target path {}: {e}", root_file.display())),
            Ok(root_meta) if is_reparse_or_symlink(&root_meta) || !root_meta.is_file() => {
                conflicts.push(format!("{rel}: path already exists as directory or link in project_root"));
            }
            Ok(_) => {
                let wt_bytes = fs::read(&wt_file)
                    .map_err(|e| format!("failed to read worktree file {}: {e}", wt_file.display()))?;
                let root_bytes = fs::read(&root_file)
                    .map_err(|e| format!("failed to read project_root file {}: {e}", root_file.display()))?;
                if wt_bytes != root_bytes {
                    conflicts.push(format!(
                        "{rel}: untracked file already exists in project_root with different content"
                    ));
                }
            }
        }
    }
    Ok(())
}

fn append_diff_pathspecs(args: &mut Vec<String>, junction_prefixes: &[String]) {
    args.push("--".into());
    if !junction_prefixes.is_empty() {
        args.push(".".into());
        for j in junction_prefixes {
            args.push(format!(":(exclude){j}"));
        }
    }
}

fn parse_nul_paths(bytes: &[u8], context: &str) -> Result<Vec<String>, String> {
    bytes
        .split(|&b| b == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            String::from_utf8(entry.to_vec())
                .map_err(|e| format!("non-UTF-8 path from {context}: {e}"))
        })
        .collect()
}

fn normalize_list(items: &[String]) -> Result<Vec<String>, String> {
    items.iter().map(|s| normalize_rel_subpath(s)).collect()
}

fn normalize_rel_subpath(rel: &str) -> Result<String, String> {
    validate_relative_subpath(rel)?;
    let clean = validate_relative_subpath(&rel.trim().replace('\\', "/"))?;
    let mut parts = Vec::new();
    for comp in clean.components() {
        if let Component::Normal(part) = comp {
            let text = part
                .to_str()
                .ok_or_else(|| format!("subpath `{rel}` is not valid UTF-8"))?;
            parts.push(text);
        }
    }
    if parts.is_empty() {
        return Err(format!("subpath `{rel}` resolves to empty path"));
    }
    Ok(parts.join("/"))
}

fn matches_path_or_dir_prefix(path: &str, prefix: &str) -> bool {
    path == prefix
        || (path.len() > prefix.len()
            && path.starts_with(prefix)
            && path.as_bytes()[prefix.len()] == b'/')
}

fn is_under_any(path: &str, prefixes: &[String]) -> bool {
    prefixes.iter().any(|prefix| matches_path_or_dir_prefix(path, prefix))
}

fn truncate_on_char_boundary(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    match text.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => text[..byte_idx].to_string(),
        None => text.to_string(),
    }
}

fn parse_git_apply_conflicts(stderr: &str) -> Vec<String> {
    let raw_errors: Vec<String> = stderr
        .lines()
        .filter_map(|line| line.trim().strip_prefix("error:"))
        .map(|rest| rest.trim().to_string())
        .filter(|msg| !msg.is_empty())
        .collect();

    let has_specific = raw_errors.iter().any(|m| m.ends_with(": patch does not apply"));
    let mut conflicts = Vec::new();
    for msg in raw_errors {
        if has_specific
            && (msg.starts_with("patch failed: ") || msg.starts_with("binary patch does not apply to "))
        {
            continue;
        }
        if !conflicts.contains(&msg) {
            conflicts.push(msg);
        }
    }
    if conflicts.is_empty() {
        let fallback = stderr.trim();
        conflicts.push(if fallback.is_empty() {
            "git apply --check rejected tracked patch".to_string()
        } else {
            fallback.to_string()
        });
    }
    conflicts
}

fn run_git_ok<I, S>(dir: &Path, args: I, context: &str) -> Result<Vec<u8>, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let clean_dir = strip_verbatim_prefix(dir);
    let output = headless_command("git")
        .arg("-C")
        .arg(&clean_dir)
        .args(args)
        .output()
        .map_err(|e| format!("failed to execute git in {}: {e}", clean_dir.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(format!("{context}: {stderr}"));
    }
    Ok(output.stdout)
}

fn run_git_apply_with_stdin(target_dir: &Path, args: &[&str], patch: &[u8]) -> Result<Output, String> {
    let clean_dir = strip_verbatim_prefix(target_dir);
    let mut child = headless_command("git")
        .arg("-C")
        .arg(&clean_dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn git apply in {}: {e}", clean_dir.display()))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "failed to open git apply stdin".to_string())?;

    let (output_res, write_res) = std::thread::scope(|s| {
        let writer = s.spawn(move || stdin.write_all(patch));
        let out = child.wait_with_output();
        let wr = writer
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("git apply stdin writer panicked")));
        (out, wr)
    });
    let output = output_res.map_err(|e| format!("failed waiting for git apply: {e}"))?;
    if let Err(e) = write_res
        && (output.status.success() || e.kind() != io::ErrorKind::BrokenPipe)
    {
        return Err(format!("failed writing patch to git apply stdin: {e}"));
    }
    Ok(output)
}

fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        (meta.file_attributes() & 0x0400) != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowed_paths_empty_allows_all_and_prefixes_respect_segment_boundaries() {
        let changed = vec![
            "src/workspace/merge.rs".to_string(),
            "src/workspace_extra/leak.rs".to_string(),
            "Cargo.toml".to_string(),
        ];
        assert!(verify_allowed_paths(&changed, &[]).unwrap().is_empty());

        let allowed = vec!["src\\workspace/".to_string(), "Cargo.toml".to_string()];
        let violations = verify_allowed_paths(&changed, &allowed).unwrap();
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].path, "src/workspace_extra/leak.rs");
        assert!(verify_allowed_paths(&changed, &["../escape".to_string()]).is_err());
    }

    #[test]
    fn truncates_patch_preview_safely_on_multibyte_char_boundaries() {
        let sample = "差异预览：纯物理隔离工作台";
        assert_eq!(truncate_on_char_boundary(sample, 0), "");
        assert_eq!(truncate_on_char_boundary(sample, 5), "差异预览：");
        assert_eq!(truncate_on_char_boundary(sample, 64), sample);
    }

    #[test]
    fn parses_git_apply_conflict_lines_without_duplicate_noise() {
        let stderr = "error: patch failed: src/app.rs:12\nerror: src/app.rs: patch does not apply\n";
        assert_eq!(
            parse_git_apply_conflicts(stderr),
            vec!["src/app.rs: patch does not apply".to_string()]
        );
    }
}
