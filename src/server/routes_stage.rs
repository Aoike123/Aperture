//! M4 交付物展台、HTTP `206 Partial Content` 分段媒体流、导演红笔批注续聊与只读目录浏览器路由。

use std::fs;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use serde_json::json;

use crate::infra::paths::{normalize_path, strip_verbatim_prefix, user_home_dir, validate_safe_id};
use crate::server::ServerState;
use crate::server::http::{
    HttpError, HttpRequest, HttpResponse, stream_file_with_range, write_http_response,
};
use crate::server::routes::{
    StartTurnReq, clean_opt, ensure_session_exists, lock_io, parse_opt_query, spawn_member_turn,
};
use crate::session::{Session, WorkspaceMode};
use crate::stage::{
    NewAnnotation, NormalizedRegion, ResolvedDeliverableFile, format_annotation_prompt,
    list_annotations, record_annotation, resolve_member_deliverable, scan_session_deliverables,
};
use crate::workspace::merge::{inspect_worktree_diff, merge_worktree_to_root, preflight_merge};

const DEFAULT_DIFF_PREVIEW_CHARS: usize = 16_384;

/// 流式输出成员工作区内的交付物，支持 RFC 7233 `Range: bytes=start-end`（`206 Partial Content`）。
pub(crate) fn handle_stream_deliverable(
    stream: &mut TcpStream,
    state: &Arc<ServerState>,
    session_id: &str,
    req: &HttpRequest,
) {
    match resolve_deliverable_for_stream(state, session_id, req) {
        Ok(resolved) => {
            let range_hdr = req.headers.get("range").map(String::as_str);
            let _ = stream_file_with_range(
                stream,
                &resolved.abs_path,
                &resolved.mime_type,
                range_hdr,
            );
        }
        Err(err) => {
            let _ = write_http_response(stream, &HttpResponse::from_error(&err));
        }
    }
}

fn resolve_deliverable_for_stream(
    state: &Arc<ServerState>,
    session_id: &str,
    req: &HttpRequest,
) -> Result<ResolvedDeliverableFile, HttpError> {
    let member_name = req
        .query
        .get("member")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("main");
    validate_safe_id(member_name, "member").map_err(HttpError::bad_request)?;
    let Some(rel_path) = req.query.get("path").map(|s| s.trim()).filter(|s| !s.is_empty()) else {
        return Err(HttpError::bad_request("missing `path` query parameter"));
    };

    let session = {
        let _guard = lock_io(state)?;
        ensure_session_exists(state, session_id)?;
        state
            .load_authoritative_session(session_id)
            .map_err(HttpError::internal)?
    };

    resolve_member_deliverable(&state.paths, &session, member_name, rel_path).map_err(|e| {
        let lower = e.to_ascii_lowercase();
        if lower.contains("not found") || lower.contains("does not exist") {
            HttpError::not_found(e)
        } else {
            HttpError::bad_request(e)
        }
    })
}

pub(crate) fn handle_get_deliverables(
    state: &Arc<ServerState>,
    session_id: &str,
) -> Result<HttpResponse, HttpError> {
    let session = {
        let _guard = lock_io(state)?;
        ensure_session_exists(state, session_id)?;
        state
            .load_authoritative_session(session_id)
            .map_err(HttpError::internal)?
    };
    let deliverables =
        scan_session_deliverables(&state.paths, &session).map_err(HttpError::internal)?;
    Ok(HttpResponse::json(200, &json!({ "deliverables": deliverables })))
}

pub(crate) fn handle_get_annotations(
    state: &Arc<ServerState>,
    session_id: &str,
) -> Result<HttpResponse, HttpError> {
    ensure_session_exists(state, session_id)?;
    let annotations = list_annotations(&state.paths, session_id).map_err(HttpError::internal)?;
    Ok(HttpResponse::json(200, &json!({ "annotations": annotations })))
}

#[derive(Debug, Deserialize)]
struct PostAnnotationReq {
    member: Option<String>,
    target_path: String,
    media_time_ms: Option<u64>,
    line_number: Option<u32>,
    region_bp: Option<NormalizedRegion>,
    snapshot_png_base64: Option<String>,
    note: String,
    #[serde(default)]
    run_turn: Option<bool>,
    engine: Option<String>,
    #[serde(default)]
    fallback: Vec<String>,
    skill: Option<String>,
    model: Option<String>,
    thinking: Option<String>,
}

pub(crate) fn handle_post_annotation(
    state: &Arc<ServerState>,
    session_id: &str,
    req: &HttpRequest,
) -> Result<HttpResponse, HttpError> {
    let body: PostAnnotationReq = req.json()?;
    let member_name = clean_opt(body.member).unwrap_or_else(|| "main".to_string());
    validate_safe_id(&member_name, "member").map_err(HttpError::bad_request)?;

    let annotation = {
        let _guard = lock_io(state)?;
        ensure_session_exists(state, session_id)?;
        record_annotation(
            &state.paths,
            session_id,
            NewAnnotation {
                member: member_name.clone(),
                target_path: body.target_path,
                media_time_ms: body.media_time_ms,
                line_number: body.line_number,
                region_bp: body.region_bp,
                snapshot_png_base64: body.snapshot_png_base64,
                note: body.note,
            },
        )
        .map_err(HttpError::bad_request)?
    };

    state.sse_hub.broadcast_value(
        session_id,
        &json!({
            "kind": "annotation_added",
            "session_id": session_id,
            "member": member_name,
            "annotation": annotation,
            "event": { "type": "annotation_added", "annotation": annotation },
        }),
    );

    let turn_started = if body.run_turn == Some(true) {
        let prompt = format_annotation_prompt(&annotation);
        match spawn_member_turn(
            state,
            session_id,
            StartTurnReq {
                member: Some(member_name),
                engine: body.engine,
                fallback: body.fallback,
                model: body.model,
                thinking: body.thinking,
                skill: body.skill,
                auto_context: Some(true),
                prompt,
            },
        ) {
            Ok(_) => true,
            Err(e) if e.status == 409 => false,
            Err(err) => return Err(err),
        }
    } else {
        false
    };

    Ok(HttpResponse::json(
        201,
        &json!({ "annotation": annotation, "turn_started": turn_started }),
    ))
}

/// `GET /api/fs/dirs?path=<dir>`：纯 `std::fs` 零子进程只读目录浏览器（供 `+ Add project` 弹窗使用）。
pub(crate) fn handle_list_fs_dirs(req: &HttpRequest) -> Result<HttpResponse, HttpError> {
    const MAX_DIR_ENTRIES: usize = 200;
    let raw_path = req.query.get("path").map(|s| s.trim()).unwrap_or("");
    if raw_path.is_empty() {
        #[cfg(windows)]
        {
            let mut roots = Vec::new();
            if let Ok(home) = user_home_dir()
                && home.is_dir()
            {
                let disp = home.display().to_string();
                roots.push(json!({
                    "name": format!("Home ({disp})"),
                    "path": disp,
                    "is_git_repo": home.join(".git").exists(),
                }));
            }
            for letter in b'A'..=b'Z' {
                let drive = PathBuf::from(format!("{}:\\", letter as char));
                if drive.is_dir() {
                    let disp = drive.display().to_string();
                    roots.push(json!({
                        "name": disp,
                        "path": disp,
                        "is_git_repo": drive.join(".git").exists(),
                    }));
                }
            }
            return Ok(HttpResponse::json(
                200,
                &json!({ "current": "", "parent": null, "is_git_repo": false, "entries": roots }),
            ));
        }
        #[cfg(not(windows))]
        {
            return list_single_dir(Path::new("/"), MAX_DIR_ENTRIES);
        }
    }

    let target = normalize_path(Path::new(raw_path));
    if !target.is_dir() {
        return Err(HttpError::bad_request(format!(
            "directory does not exist: {}",
            target.display()
        )));
    }
    list_single_dir(&target, MAX_DIR_ENTRIES)
}

fn list_single_dir(target: &Path, cap: usize) -> Result<HttpResponse, HttpError> {
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty() && *p != target)
        .map(|p| strip_verbatim_prefix(p).display().to_string());
    let read_dir = fs::read_dir(target).map_err(|e| {
        HttpError::bad_request(format!("cannot read directory {}: {e}", target.display()))
    })?;

    let mut rows: Vec<(String, String, bool)> = Vec::new();
    for entry in read_dir.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.is_empty() || name.starts_with('.') || name.starts_with('$') {
            continue;
        }
        let sub = strip_verbatim_prefix(&entry.path());
        if !sub.is_dir() || is_hidden_entry(&entry) {
            continue;
        }
        let is_git = sub.join(".git").exists();
        rows.push((name, sub.display().to_string(), is_git));
    }
    rows.sort_by(|a, b| {
        a.0.to_ascii_lowercase()
            .cmp(&b.0.to_ascii_lowercase())
            .then_with(|| a.0.cmp(&b.0))
    });
    rows.truncate(cap);
    let entries: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|(name, path, is_git_repo)| {
            json!({ "name": name, "path": path, "is_git_repo": is_git_repo })
        })
        .collect();

    Ok(HttpResponse::json(
        200,
        &json!({
            "current": target.display().to_string(),
            "parent": parent,
            "is_git_repo": target.join(".git").exists(),
            "entries": entries,
        }),
    ))
}

fn is_hidden_entry(entry: &fs::DirEntry) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
        entry
            .metadata()
            .is_ok_and(|m| (m.file_attributes() & FILE_ATTRIBUTE_HIDDEN) != 0)
    }
    #[cfg(not(windows))]
    {
        let _ = entry;
        false
    }
}

pub(crate) fn handle_get_diff(
    state: &Arc<ServerState>,
    session_id: &str,
    req: &HttpRequest,
) -> Result<HttpResponse, HttpError> {
    ensure_session_exists(state, session_id)?;
    let member_name = req
        .query
        .get("member")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("main");
    validate_safe_id(member_name, "member").map_err(HttpError::bad_request)?;
    let max_chars = parse_opt_query::<usize>(req, "max_chars")?.unwrap_or(DEFAULT_DIFF_PREVIEW_CHARS);

    let session = state.load_authoritative_session(session_id).map_err(HttpError::internal)?;
    let lease_id = resolve_share_lease(&session, member_name)?;
    let diff = inspect_worktree_diff(&state.paths, &session.project_id, &lease_id, max_chars)
        .map_err(HttpError::bad_request)?;
    let preflight = preflight_merge(&state.paths, &session.project_id, &lease_id, &[])
        .map_err(HttpError::bad_request)?;
    Ok(HttpResponse::json(
        200,
        &json!({
            "member": member_name, "lease_id": diff.lease_id,
            "changed_files": diff.changed_files, "diff_stat": diff.diff_stat,
            "patch_preview": diff.patch_preview, "diff": diff, "preflight": preflight,
        }),
    ))
}

#[derive(Debug, Deserialize)]
struct MergeMemberReq {
    member: String,
    #[serde(default)]
    allowed_paths: Vec<String>,
    #[serde(default)]
    release: bool,
    #[serde(default)]
    dry_run: bool,
}

pub(crate) fn handle_merge_member(
    state: &Arc<ServerState>,
    session_id: &str,
    req: &HttpRequest,
) -> Result<HttpResponse, HttpError> {
    let body: MergeMemberReq = req.json()?;
    let member_name = body.member.trim();
    validate_safe_id(member_name, "member").map_err(HttpError::bad_request)?;
    if state.cancel_registry.active_members(session_id).iter().any(|m| m == member_name) {
        return Err(HttpError::conflict(format!("cannot merge `{member_name}` while its turn is active")));
    }

    let _guard = lock_io(state)?;
    ensure_session_exists(state, session_id)?;
    let mut session = state.load_authoritative_session(session_id).map_err(HttpError::internal)?;
    let lease_id = resolve_share_lease(&session, member_name)?;
    let preflight = preflight_merge(&state.paths, &session.project_id, &lease_id, &body.allowed_paths)
        .map_err(HttpError::bad_request)?;

    if body.dry_run {
        return Ok(HttpResponse::json(
            200,
            &json!({ "member": member_name, "dry_run": true, "preflight": preflight, "outcome": null }),
        ));
    }
    if !preflight.can_apply {
        return Ok(HttpResponse::json(
            409,
            &json!({
                "error": "merge preflight blocked due to scope violations or conflicts",
                "member": member_name, "preflight": preflight,
            }),
        ));
    }

    let outcome = merge_worktree_to_root(
        &state.paths, &session.project_id, &lease_id, &body.allowed_paths, body.release,
    )
    .map_err(HttpError::conflict)?;
    if outcome.released_lease {
        if let Some(m) = session.member_mut(member_name) {
            m.lease_id = None;
            m.workspace_mode = WorkspaceMode::Inherit;
        }
        session.save(&state.paths).map_err(HttpError::internal)?;
        state.record_authoritative_session(&session);
    }

    Ok(HttpResponse::json(
        200,
        &json!({
            "member": member_name, "lease_id": outcome.lease_id,
            "applied_files": outcome.applied_files, "released_lease": outcome.released_lease,
            "preflight": preflight, "outcome": outcome,
        }),
    ))
}

fn resolve_share_lease(session: &Session, member_name: &str) -> Result<String, HttpError> {
    let member = session.member(member_name).ok_or_else(|| {
        HttpError::not_found(format!("member `{member_name}` not found in session `{}`", session.session_id))
    })?;
    if member.workspace_mode != WorkspaceMode::Share {
        return Err(HttpError::bad_request(format!(
            "member `{member_name}` uses `inherit` mode and has no isolated worktree lease"
        )));
    }
    member.lease_id.clone().ok_or_else(|| {
        HttpError::bad_request(format!("member `{member_name}` has no active worktree lease"))
    })
}
