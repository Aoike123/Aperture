//! 零记账交付物自动发现与工作区边界内媒体文件安全解析。

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

use crate::infra::paths::{AperturePaths, strip_verbatim_prefix, validate_relative_subpath};
use crate::session::{Member, Session, WorkspaceMode};
use crate::workspace::worktree;

const MAX_DELIVERABLES: usize = 200;
const SKIPPED_DIR_NAMES: &[&str] = &[".git", "target", "node_modules", ".venv", ".cache"];
const DOC_MD_CONTAINERS: &[&str] = &["artifacts", "output", "deliverables"];

/// 自动识别的交付物媒体大类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliverableKind {
    Video,
    Audio,
    Image,
    Html,
    Document,
}

/// 单个成员工作区内发现的可预览交付物条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliverableItem {
    pub member: String,
    pub workspace_mode: WorkspaceMode,
    pub lease_id: Option<String>,
    pub rel_path: String,
    pub kind: DeliverableKind,
    pub mime_type: String,
    pub size_bytes: u64,
    pub modified_epoch_secs: u64,
}

/// 经工作区边界与符号链接防逃逸校验后的本地可读交付物句柄。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedDeliverableFile {
    pub abs_path: PathBuf,
    pub mime_type: String,
    pub size_bytes: u64,
}

/// 扫描会话所有成员的有效工作目录（`Inherit` 主仓或 `Share` Worktree），
/// 自动发现音视频、图像、HTML 与产物文档，绝不递归进入依赖目录或 Windows Junction。
pub fn scan_session_deliverables(
    paths: &AperturePaths,
    session: &Session,
) -> Result<Vec<DeliverableItem>, String> {
    let mut items = Vec::new();

    for member in &session.members {
        let Some((work_dir, junction_prefixes)) = resolve_member_root_for_scan(paths, session, member)? else {
            continue;
        };
        walk_member_dir(
            member,
            &work_dir,
            &work_dir,
            &junction_prefixes,
            &mut items,
        )?;
    }

    items.sort_by(|a, b| {
        b.modified_epoch_secs
            .cmp(&a.modified_epoch_secs)
            .then_with(|| a.member.cmp(&b.member))
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });
    if items.len() > MAX_DELIVERABLES {
        items.truncate(MAX_DELIVERABLES);
    }
    Ok(items)
}

/// 解析并校验指定成员工作区内的相对文件路径：
/// 拒绝路径穿越、`.git` 目录、`mounted_junctions` 挂载目录及越出工作区根目录的软链/联接点逃逸。
pub fn resolve_member_deliverable(
    paths: &AperturePaths,
    session: &Session,
    member_name: &str,
    rel_path: &str,
) -> Result<ResolvedDeliverableFile, String> {
    let member = session
        .member(member_name)
        .ok_or_else(|| format!("member `{member_name}` not found in session `{}`", session.session_id))?;

    let (work_dir, junction_prefixes) = resolve_member_root_strict(paths, session, member)?;
    let clean_rel = validate_relative_subpath(rel_path)?;
    let norm_rel = normalize_rel_subpath(rel_path)?;

    if norm_rel == ".git"
        || norm_rel.starts_with(".git/")
        || norm_rel.split('/').any(|seg| seg == ".git")
    {
        return Err(format!("access to `.git` path `{norm_rel}` is forbidden"));
    }
    if is_under_any(&norm_rel, &junction_prefixes) {
        return Err(format!(
            "access to mounted junction path `{norm_rel}` is forbidden"
        ));
    }

    let canon_root = strip_verbatim_prefix(
        &fs::canonicalize(&work_dir)
            .map_err(|e| format!("failed to canonicalize workspace {}: {e}", work_dir.display()))?,
    );
    let candidate = work_dir.join(&clean_rel);
    let canon_file = strip_verbatim_prefix(
        &fs::canonicalize(&candidate)
            .map_err(|e| format!("deliverable `{norm_rel}` not found: {e}"))?,
    );

    if !is_path_within_root(&canon_file, &canon_root) {
        return Err(format!(
            "deliverable `{norm_rel}` escapes member workspace boundary"
        ));
    }

    let meta = fs::metadata(&canon_file)
        .map_err(|e| format!("failed to inspect deliverable {}: {e}", canon_file.display()))?;
    if !meta.is_file() {
        return Err(format!("deliverable `{norm_rel}` is not a regular file"));
    }

    let mime_type = classify_deliverable(&norm_rel)
        .map(|(_, mime)| mime.to_string())
        .unwrap_or_else(|| fallback_mime_for_path(&norm_rel).to_string());

    Ok(ResolvedDeliverableFile {
        abs_path: canon_file,
        mime_type,
        size_bytes: meta.len(),
    })
}

fn resolve_member_root_for_scan(
    paths: &AperturePaths,
    session: &Session,
    member: &Member,
) -> Result<Option<(PathBuf, Vec<String>)>, String> {
    match member.workspace_mode {
        WorkspaceMode::Inherit => {
            if !session.project_root.is_dir() {
                return Err(format!(
                    "session project_root does not exist: {}",
                    session.project_root.display()
                ));
            }
            Ok(Some((session.project_root.clone(), Vec::new())))
        }
        WorkspaceMode::Share => {
            let Some(lease_id) = member.lease_id.as_deref() else {
                return Ok(None);
            };
            if !paths.worktree_meta_file(&session.project_id, lease_id).is_file() {
                return Ok(None);
            }
            let lease = worktree::load_lease(paths, &session.project_id, lease_id)?;
            if !lease.worktree_dir.is_dir() {
                return Ok(None);
            }
            let junctions = normalize_list(&lease.mounted_junctions)?;
            Ok(Some((lease.worktree_dir, junctions)))
        }
    }
}

fn resolve_member_root_strict(
    paths: &AperturePaths,
    session: &Session,
    member: &Member,
) -> Result<(PathBuf, Vec<String>), String> {
    match member.workspace_mode {
        WorkspaceMode::Inherit => {
            if !session.project_root.is_dir() {
                return Err(format!(
                    "session project_root does not exist: {}",
                    session.project_root.display()
                ));
            }
            Ok((session.project_root.clone(), Vec::new()))
        }
        WorkspaceMode::Share => {
            let lease_id = member
                .lease_id
                .as_deref()
                .ok_or_else(|| format!("share member `{}` has no active worktree lease", member.name))?;
            let lease = worktree::load_lease(paths, &session.project_id, lease_id)?;
            if !lease.worktree_dir.is_dir() {
                return Err(format!(
                    "worktree directory does not exist: {}",
                    lease.worktree_dir.display()
                ));
            }
            let junctions = normalize_list(&lease.mounted_junctions)?;
            Ok((lease.worktree_dir, junctions))
        }
    }
}

fn walk_member_dir(
    member: &Member,
    root: &Path,
    current: &Path,
    junction_prefixes: &[String],
    out: &mut Vec<DeliverableItem>,
) -> Result<(), String> {
    let entries = fs::read_dir(current)
        .map_err(|e| format!("failed to read directory {}: {e}", current.display()))?;

    for entry in entries {
        let entry = entry.map_err(|e| format!("directory entry error in {}: {e}", current.display()))?;
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if is_reparse_or_symlink(&meta) {
            continue;
        }

        let rel = match path.strip_prefix(root) {
            Ok(r) => r,
            Err(_) => continue,
        };
        let Some(rel_slash) = path_to_forward_slashes(rel) else {
            continue;
        };
        if is_under_any(&rel_slash, junction_prefixes) {
            continue;
        }

        if meta.is_dir() {
            let dir_name = entry.file_name();
            if let Some(name_str) = dir_name.to_str()
                && SKIPPED_DIR_NAMES.contains(&name_str)
            {
                continue;
            }
            walk_member_dir(member, root, &path, junction_prefixes, out)?;
        } else if meta.is_file()
            && let Some((kind, mime)) = classify_deliverable(&rel_slash)
        {
            let modified_epoch_secs = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            out.push(DeliverableItem {
                member: member.name.clone(),
                workspace_mode: member.workspace_mode,
                lease_id: member.lease_id.clone(),
                rel_path: rel_slash,
                kind,
                mime_type: mime.to_string(),
                size_bytes: meta.len(),
                modified_epoch_secs,
            });
        }
    }
    Ok(())
}

fn classify_deliverable(rel_slash: &str) -> Option<(DeliverableKind, &'static str)> {
    let ext = Path::new(rel_slash)
        .extension()
        .and_then(|s| s.to_str())?
        .to_ascii_lowercase();

    match ext.as_str() {
        "mp4" => Some((DeliverableKind::Video, "video/mp4")),
        "webm" => Some((DeliverableKind::Video, "video/webm")),
        "mov" => Some((DeliverableKind::Video, "video/quicktime")),
        "wav" => Some((DeliverableKind::Audio, "audio/wav")),
        "mp3" => Some((DeliverableKind::Audio, "audio/mpeg")),
        "ogg" => Some((DeliverableKind::Audio, "audio/ogg")),
        "m4a" => Some((DeliverableKind::Audio, "audio/mp4")),
        "png" => Some((DeliverableKind::Image, "image/png")),
        "jpg" | "jpeg" => Some((DeliverableKind::Image, "image/jpeg")),
        "webp" => Some((DeliverableKind::Image, "image/webp")),
        "gif" => Some((DeliverableKind::Image, "image/gif")),
        "svg" => Some((DeliverableKind::Image, "image/svg+xml")),
        "html" | "htm" => Some((DeliverableKind::Html, "text/html")),
        "pdf" => Some((DeliverableKind::Document, "application/pdf")),
        "md" if is_under_deliverable_doc_dir(rel_slash) => {
            Some((DeliverableKind::Document, "text/markdown"))
        }
        _ => None,
    }
}

fn fallback_mime_for_path(rel_slash: &str) -> &'static str {
    let ext = Path::new(rel_slash)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match ext.as_str() {
        "md" => "text/markdown",
        "txt" | "log" => "text/plain",
        "css" => "text/css",
        "js" | "mjs" => "application/javascript",
        "json" => "application/json",
        _ => "application/octet-stream",
    }
}

fn is_under_deliverable_doc_dir(rel_slash: &str) -> bool {
    let mut segments: Vec<&str> = rel_slash.split('/').collect();
    segments.pop();
    segments
        .into_iter()
        .any(|seg| DOC_MD_CONTAINERS.iter().any(|allowed| seg.eq_ignore_ascii_case(allowed)))
}

fn is_path_within_root(canon_file: &Path, canon_root: &Path) -> bool {
    #[cfg(windows)]
    {
        let root_str = canon_root.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
        let file_str = canon_file.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
        let prefix = root_str.trim_end_matches('/');
        file_str.len() > prefix.len()
            && file_str.starts_with(prefix)
            && file_str.as_bytes()[prefix.len()] == b'/'
    }
    #[cfg(not(windows))]
    {
        canon_file != canon_root && canon_file.starts_with(canon_root)
    }
}

fn path_to_forward_slashes(rel: &Path) -> Option<String> {
    let mut parts = Vec::new();
    for comp in rel.components() {
        if let Component::Normal(os) = comp {
            parts.push(os.to_str()?);
        }
    }
    if parts.is_empty() { None } else { Some(parts.join("/")) }
}

fn normalize_list(items: &[String]) -> Result<Vec<String>, String> {
    items.iter().map(|s| normalize_rel_subpath(s)).collect()
}

fn normalize_rel_subpath(rel: &str) -> Result<String, String> {
    validate_relative_subpath(rel)?;
    let clean = validate_relative_subpath(&rel.trim().replace('\\', "/"))?;
    path_to_forward_slashes(&clean)
        .ok_or_else(|| format!("subpath `{rel}` resolves to empty path"))
}

fn is_under_any(path: &str, prefixes: &[String]) -> bool {
    prefixes.iter().any(|prefix| {
        path == prefix
            || (path.len() > prefix.len()
                && path.starts_with(prefix)
                && path.as_bytes()[prefix.len()] == b'/')
    })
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
