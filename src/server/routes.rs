//! 核心会话、后台轮次流式执行与进程树取消、SSE 通道、`#seq` 白板、轨迹及 Worktree 合入路由；
//! 同时统一接入回环 CSRF `Origin` 门禁、静态前端资产与 `routes_studio` 扩展路由。

use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;

use serde::Deserialize;
use serde_json::json;

use crate::collab::{
    BoardPost, WakeupConfig, append_post, dispatch_board_wakeups, list_skills, read_posts_since,
    resolve_skill_path,
};
use crate::economy::{EconomyLedger, SlotQuotaRecord};
use crate::engine::event::{AgentEvent, RunOptions, TurnStatus};
use crate::engine::rotate::{RotationOptions, run_member_turn_with_hook};
use crate::engine::switcher::{EngineSlot, EngineSwitcher, RouteRequest};
use crate::infra::git;
use crate::infra::paths::validate_safe_id;
use crate::infra::trace::{format_trace_board, read_trace_events};
use crate::server::ServerState;
use crate::server::http::{
    HttpError, HttpRequest, HttpResponse, read_http_request, split_path_segments,
    verify_csrf_origin, write_http_response, write_sse_stream, write_static_asset,
};
use crate::server::{routes_stage, routes_studio, ui};
use crate::session::{Session, WorkspaceMode, transcript};
use crate::workspace::SharedWorkspace;
use crate::workspace::worktree::AllocateOptions;
use crate::{APP_NAME, APP_VERSION};

/// 处理单条入站 TCP 连接：先执行 CSRF `Origin` 门禁，再分发静态资产、SSE/媒体流或 JSON 路由。
pub(crate) fn handle_connection(mut stream: TcpStream, state: Arc<ServerState>) {
    let req = match read_http_request(&mut stream) {
        Ok(Some(r)) => r,
        Ok(None) => return,
        Err(err) => {
            let _ = write_http_response(&mut stream, &HttpResponse::from_error(&err));
            return;
        }
    };

    if let Err(csrf_err) = verify_csrf_origin(&req) {
        let _ = write_http_response(&mut stream, &HttpResponse::from_error(&csrf_err));
        return;
    }

    let segments = split_path_segments(&req.path);
    if let Some((content_type, body)) = ui::resolve_static_asset(&segments) {
        if req.method == "GET" {
            let _ = write_static_asset(&mut stream, content_type, body.as_bytes());
        } else {
            let err = HttpError::method_not_allowed(format!("method `{}` not allowed on `{}`", req.method, req.path));
            let _ = write_http_response(&mut stream, &HttpResponse::from_error(&err));
        }
        return;
    }

    if req.method == "GET" && matches!(segments.as_slice(), ["api", "sessions", _, "events"]) {
        match ensure_session_exists(&state, segments[2]) {
            Ok(()) => write_sse_stream(stream, state.sse_hub.subscribe(segments[2].to_string()), Arc::clone(&state.shutting_down)),
            Err(err) => { let _ = write_http_response(&mut stream, &HttpResponse::from_error(&err)); }
        }
        return;
    }

    if req.method == "GET" && matches!(segments.as_slice(), ["api", "sessions", _, "file"]) {
        routes_stage::handle_stream_deliverable(&mut stream, &state, segments[2], &req);
        return;
    }

    let resp = dispatch_http(&state, &req, &segments).unwrap_or_else(|err| HttpResponse::from_error(&err));
    let _ = write_http_response(&mut stream, &resp);
}

fn dispatch_http(state: &Arc<ServerState>, req: &HttpRequest, segments: &[&str]) -> Result<HttpResponse, HttpError> {
    if let Some(studio_res) = routes_studio::try_dispatch_studio(state, req, segments) {
        return studio_res;
    }
    match (req.method.as_str(), segments) {
        ("GET", ["api", "status"]) => handle_get_status(state),
        ("GET", ["api", "sessions"]) => handle_list_sessions(state),
        ("POST", ["api", "sessions"]) => handle_create_session(state, req),
        ("GET", ["api", "sessions", id]) => handle_get_session(state, id),
        ("PUT", ["api", "sessions", id]) => routes_studio::handle_rename_session(state, id, req),
        ("DELETE", ["api", "sessions", id]) => routes_studio::handle_delete_session(state, id),
        ("POST", ["api", "sessions", id, "members"]) => handle_add_member(state, id, req),
        ("POST", ["api", "sessions", id, "turns"]) => handle_start_turn(state, id, req),
        ("POST", ["api", "sessions", id, "cancel"]) => handle_cancel_turn(state, id, req),
        ("GET", ["api", "sessions", id, "board"]) => handle_get_board(state, id, req),
        ("POST", ["api", "sessions", id, "board"]) => handle_post_board(state, id, req),
        ("GET", ["api", "sessions", id, "trace"]) => handle_get_trace(state, id, req),
        ("GET", ["api", "sessions", id, "diff"]) => routes_stage::handle_get_diff(state, id, req),
        ("POST", ["api", "sessions", id, "merge"]) => routes_stage::handle_merge_member(state, id, req),
        (_, ["api", "status" | "sessions"]) | (_, ["api", "sessions", _]) => {
            Err(HttpError::method_not_allowed(format!("method `{}` not allowed on `{}`", req.method, req.path)))
        }
        (_, ["api", "sessions", _, "members" | "turns" | "cancel" | "events" | "board" | "trace" | "diff" | "merge" | "file"]) => {
            Err(HttpError::method_not_allowed(format!("method `{}` not allowed on `{}`", req.method, req.path)))
        }
        _ => Err(HttpError::not_found(format!("route `{}` not found", req.path))),
    }
}

fn handle_get_status(state: &Arc<ServerState>) -> Result<HttpResponse, HttpError> {
    let switcher = state.current_switcher().map_err(HttpError::internal)?;
    let profiles: Vec<serde_json::Value> = switcher
        .profiles()
        .iter()
        .map(|p| {
            let slot = EngineSlot::new(p.engine, p.name.clone()).key();
            json!({ "slot": slot, "name": p.name, "engine": p.engine, "model": p.model, "isolated_home": p.isolated_home })
        })
        .collect();
    let default_order: Vec<String> = switcher.default_order().iter().map(EngineSlot::key).collect();
    let economy_records: Vec<SlotQuotaRecord> = EconomyLedger::load(&state.paths)
        .map_err(HttpError::internal)?
        .records()
        .to_vec();
    let skills = list_skills(&state.paths).map_err(HttpError::internal)?;
    let default_repo = state.default_repo.as_ref().map(|p| p.display().to_string());
    let default_repo_branch = state
        .default_repo
        .as_deref()
        .and_then(|p| git::current_branch(p).ok().flatten());
    Ok(HttpResponse::json(200, &json!({
        "app": APP_NAME, "version": APP_VERSION,
        "default_repo": default_repo, "default_repo_branch": default_repo_branch,
        "profiles": profiles, "default_order": default_order,
        "economy_records": economy_records, "skills": skills,
    })))
}

fn handle_list_sessions(state: &Arc<ServerState>) -> Result<HttpResponse, HttpError> {
    let _guard = lock_io(state)?;
    let sessions = Session::list(&state.paths).map_err(HttpError::internal)?;
    Ok(HttpResponse::json(200, &json!({ "sessions": sessions })))
}

#[derive(Debug, Default, Deserialize)]
struct InitialMemberSpec {
    name: String,
    #[serde(default)]
    mode: Option<String>,
    include_dirty: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
struct CreateSessionReq {
    repo: Option<String>,
    session_id: Option<String>,
    title: Option<String>,
    #[serde(default)]
    add_default_member: bool,
    mode: Option<String>,
    include_dirty: Option<bool>,
    #[serde(default)]
    initial_members: Vec<InitialMemberSpec>,
}

fn handle_create_session(state: &Arc<ServerState>, req: &HttpRequest) -> Result<HttpResponse, HttpError> {
    let body: CreateSessionReq = req.json_or_default()?;
    let target_repo = match clean_opt(body.repo) {
        Some(raw) => PathBuf::from(raw),
        None => match &state.default_repo {
            Some(p) => p.clone(),
            None => std::env::current_dir().map_err(|e| HttpError::internal(format!("cwd error: {e}")))?,
        },
    };
    let default_mode = match clean_opt(body.mode) {
        Some(raw) => WorkspaceMode::parse(&raw).map_err(HttpError::bad_request)?,
        None => WorkspaceMode::Inherit,
    };
    let mut initial_specs = Vec::with_capacity(body.initial_members.len());
    for item in body.initial_members {
        let name = item.name.trim().to_string();
        validate_safe_id(&name, "member").map_err(HttpError::bad_request)?;
        if initial_specs.iter().any(|(existing, _, _)| existing == &name) {
            return Err(HttpError::bad_request(format!("duplicate initial member `{name}`")));
        }
        let m_mode = match clean_opt(item.mode) {
            Some(raw) => WorkspaceMode::parse(&raw).map_err(HttpError::bad_request)?,
            None => WorkspaceMode::Inherit,
        };
        initial_specs.push((name, m_mode, item.include_dirty));
    }

    let custom_id = clean_opt(body.session_id);
    if let Some(id) = &custom_id {
        validate_safe_id(id, "session_id").map_err(HttpError::bad_request)?;
        if state.paths.session_file(id).exists() {
            return Err(HttpError::conflict(format!("session `{id}` already exists")));
        }
    }

    let _guard = lock_io(state)?;
    let ws = SharedWorkspace::discover_or_load(&state.paths, &target_repo).map_err(HttpError::bad_request)?;
    let mut session = Session::create(&state.paths, &ws, custom_id).map_err(HttpError::bad_request)?;
    if !initial_specs.is_empty() {
        for (mname, mmode, mdirty) in initial_specs {
            let opts = AllocateOptions { lease_id: None, include_dirty: mdirty };
            if let Err(e) = session.add_member(&state.paths, &ws, &mname, mmode, opts) {
                let _ = Session::delete(&state.paths, &session.session_id);
                return Err(HttpError::bad_request(e));
            }
        }
    } else if body.add_default_member {
        let opts = AllocateOptions { lease_id: None, include_dirty: body.include_dirty };
        if let Err(e) = session.add_member(&state.paths, &ws, "main", default_mode, opts) {
            let _ = Session::delete(&state.paths, &session.session_id);
            return Err(HttpError::bad_request(e));
        }
    }
    if let Some(title) = clean_opt(body.title) {
        session.set_title(&state.paths, Some(title)).map_err(HttpError::internal)?;
    }
    state.record_authoritative_session(&session);
    Ok(HttpResponse::json(201, &json!({ "session_id": session.session_id, "session": session })))
}

fn handle_get_session(state: &Arc<ServerState>, session_id: &str) -> Result<HttpResponse, HttpError> {
    let _guard = lock_io(state)?;
    ensure_session_exists(state, session_id)?;
    let session = state.load_authoritative_session(session_id).map_err(HttpError::internal)?;
    let turns = transcript::read_all_turns(&session.transcript_path(&state.paths)).map_err(HttpError::internal)?;
    let board: Vec<BoardPost> = read_posts_since(&session.board_path(&state.paths), 0).map_err(HttpError::internal)?;
    let active_members = state.cancel_registry.active_members(session_id);
    let git_branch = git::current_branch(&session.project_root).ok().flatten();
    let extra_dirs: Vec<String> = SharedWorkspace::discover_or_load(&state.paths, &session.project_root)
        .map(|ws| ws.extra_dirs.iter().map(|p| p.display().to_string()).collect())
        .unwrap_or_default();
    Ok(HttpResponse::json(
        200,
        &json!({
            "session": session, "transcript": turns, "board": board,
            "active_members": active_members, "git_branch": git_branch, "extra_dirs": extra_dirs,
        }),
    ))
}

#[derive(Debug, Deserialize)]
struct AddMemberReq {
    name: String,
    mode: Option<String>,
    include_dirty: Option<bool>,
}

fn handle_add_member(state: &Arc<ServerState>, session_id: &str, req: &HttpRequest) -> Result<HttpResponse, HttpError> {
    let body: AddMemberReq = req.json()?;
    let member_name = body.name.trim();
    validate_safe_id(member_name, "member").map_err(HttpError::bad_request)?;
    let mode = match clean_opt(body.mode) {
        Some(raw) => WorkspaceMode::parse(&raw).map_err(HttpError::bad_request)?,
        None => WorkspaceMode::Inherit,
    };

    let _guard = lock_io(state)?;
    ensure_session_exists(state, session_id)?;
    let mut session = state.load_authoritative_session(session_id).map_err(HttpError::internal)?;
    if session.member(member_name).is_some() {
        return Err(HttpError::conflict(format!("member `{member_name}` already exists in `{session_id}`")));
    }
    let ws = SharedWorkspace::discover_or_load(&state.paths, &session.project_root).map_err(HttpError::bad_request)?;
    let opts = AllocateOptions { lease_id: None, include_dirty: body.include_dirty };
    let added = session.add_member(&state.paths, &ws, member_name, mode, opts).map_err(HttpError::bad_request)?.clone();
    state.record_authoritative_session(&session);
    Ok(HttpResponse::json(201, &json!({ "member": added, "session": session })))
}

#[derive(Debug, Deserialize)]
pub(crate) struct StartTurnReq {
    pub member: Option<String>,
    pub engine: Option<String>,
    #[serde(default)]
    pub fallback: Vec<String>,
    pub model: Option<String>,
    pub thinking: Option<String>,
    pub skill: Option<String>,
    pub auto_context: Option<bool>,
    pub prompt: String,
}

fn handle_start_turn(state: &Arc<ServerState>, session_id: &str, req: &HttpRequest) -> Result<HttpResponse, HttpError> {
    let body: StartTurnReq = req.json()?;
    let member_name = spawn_member_turn(state, session_id, body)?;
    Ok(HttpResponse::json(202, &json!({ "accepted": true, "session_id": session_id, "member": member_name })))
}

/// 供 `POST /turns` 与 `POST /annotations`（`run_turn: true`）复用的异步成员轮次启动管线。
pub(crate) fn spawn_member_turn(
    state: &Arc<ServerState>,
    session_id: &str,
    body: StartTurnReq,
) -> Result<String, HttpError> {
    if body.prompt.trim().is_empty() {
        return Err(HttpError::bad_request("turn `prompt` cannot be empty"));
    }
    let member_name = clean_opt(body.member).unwrap_or_else(|| "main".to_string());
    validate_safe_id(&member_name, "member").map_err(HttpError::bad_request)?;

    let (preferred_slot, auto_rotate) = match clean_opt(body.engine) {
        Some(raw) if raw.eq_ignore_ascii_case("auto") => (None, true),
        Some(raw) => (Some(EngineSlot::parse(&raw).map_err(HttpError::bad_request)?), false),
        None => (None, false),
    };
    let mut fallback_slots = Vec::new();
    for item in body.fallback.iter().map(|s| s.trim()).filter(|s| !s.is_empty()) {
        fallback_slots.push(EngineSlot::parse(item).map_err(HttpError::bad_request)?);
    }
    let mut skill_paths = Vec::new();
    if let Some(raw_skill) = clean_opt(body.skill) {
        skill_paths.push(resolve_skill_path(&state.paths, &raw_skill).map_err(HttpError::bad_request)?);
    }

    let switcher = state.current_switcher().map_err(HttpError::internal)?;
    let (ws, mut session) = {
        let _guard = lock_io(state)?;
        ensure_session_exists(state, session_id)?;
        let mut sess = state.load_authoritative_session(session_id).map_err(HttpError::internal)?;
        let ws = SharedWorkspace::discover_or_load(&state.paths, &sess.project_root).map_err(HttpError::bad_request)?;
        if sess.member(&member_name).is_none() {
            if member_name == "main" {
                sess.add_member(&state.paths, &ws, "main", WorkspaceMode::Inherit, AllocateOptions::default())
                    .map_err(HttpError::internal)?;
                state.record_authoritative_session(&sess);
            } else {
                return Err(HttpError::not_found(format!("member `{member_name}` not found in `{session_id}`")));
            }
        }
        if sess.title.is_none()
            && let Some(derived) = Session::derive_title_from_prompt(&body.prompt)
        {
            sess.set_title(&state.paths, Some(derived)).map_err(HttpError::internal)?;
            state.record_authoritative_session(&sess);
        }
        (ws, sess)
    };

    let Some(turn_guard) = state.cancel_registry.try_begin_turn(session_id, &member_name) else {
        return Err(HttpError::conflict(format!(
            "member `{member_name}` already has an active running turn in session `{session_id}`"
        )));
    };

    let model = clean_opt(body.model);
    let route_req = RouteRequest {
        preferred_engine: preferred_slot.as_ref().map(|s| s.engine),
        preferred_profile: preferred_slot.as_ref().map(|s| s.profile.clone()),
        model_override: model.clone(),
        member_name: member_name.clone(),
    };
    let run_opts = RunOptions {
        prompt: body.prompt, skill_paths, model_override: model,
        thinking_level: clean_opt(body.thinking), ..Default::default()
    };
    let rotation_opts = RotationOptions {
        fallback_slots, auto_rotate, auto_context: body.auto_context.unwrap_or(true),
        trace_enabled: None, agy_bridge_override: None,
    };

    let bg_state = Arc::clone(state);
    let sid = session_id.to_string();
    let mname = member_name.clone();
    thread::Builder::new()
        .name(format!("aperture-turn-{sid}-{mname}"))
        .spawn(move || {
            let mut deferred_completed: Option<AgentEvent> = None;
            let outcome = {
                let _active_guard = turn_guard;
                let res = run_member_turn_with_hook(
                    &bg_state.paths, &ws, &mut session, &mname, &switcher,
                    &route_req, &run_opts, &rotation_opts,
                    |handle| bg_state.cancel_registry.register_handle(&sid, &mname, handle),
                    &mut |ev| {
                        if matches!(ev, AgentEvent::TurnCompleted { .. }) {
                            deferred_completed = Some(ev.clone());
                        } else {
                            bg_state.sse_hub.broadcast_agent_event(&sid, &mname, ev);
                        }
                    },
                );
                bg_state.reconcile_member_turn(&session, &mname);
                res
            };
            match outcome {
                Ok(_) => {
                    if let Some(done_ev) = deferred_completed {
                        bg_state.sse_hub.broadcast_agent_event(&sid, &mname, &done_ev);
                    }
                }
                Err(err) => {
                    bg_state.sse_hub.broadcast_agent_event(&sid, &mname, &AgentEvent::Error { message: err.clone() });
                    let fail_ev = AgentEvent::TurnCompleted {
                        status: TurnStatus::Failed, final_text: String::new(),
                        native_session_id: None, error_message: Some(err),
                    };
                    bg_state.sse_hub.broadcast_agent_event(&sid, &mname, &fail_ev);
                }
            }
        })
        .map_err(|e| HttpError::internal(format!("failed to spawn turn worker: {e}")))?;

    Ok(member_name)
}

#[derive(Debug, Default, Deserialize)]
struct CancelTurnReq {
    member: Option<String>,
}

fn handle_cancel_turn(state: &Arc<ServerState>, session_id: &str, req: &HttpRequest) -> Result<HttpResponse, HttpError> {
    ensure_session_exists(state, session_id)?;
    let body: CancelTurnReq = req.json_or_default()?;
    let target_member = clean_opt(body.member);
    if let Some(m) = &target_member {
        validate_safe_id(m, "member").map_err(HttpError::bad_request)?;
    }
    let cancelled = state.cancel_registry.cancel(session_id, target_member.as_deref());
    Ok(HttpResponse::json(200, &json!({ "cancelled": cancelled })))
}

fn handle_get_board(state: &Arc<ServerState>, session_id: &str, req: &HttpRequest) -> Result<HttpResponse, HttpError> {
    ensure_session_exists(state, session_id)?;
    let since = parse_opt_query::<u64>(req, "since")?.unwrap_or(0);
    let posts = read_posts_since(&state.paths.session_board_file(session_id), since).map_err(HttpError::internal)?;
    Ok(HttpResponse::json(200, &json!({ "session_id": session_id, "posts": posts })))
}

#[derive(Debug, Deserialize)]
struct PostBoardReq {
    author: Option<String>,
    body: String,
    #[serde(default)]
    wake: bool,
}

fn handle_post_board(state: &Arc<ServerState>, session_id: &str, req: &HttpRequest) -> Result<HttpResponse, HttpError> {
    let body: PostBoardReq = req.json()?;
    let author = clean_opt(body.author).unwrap_or_else(|| "user".to_string());

    let (post, mut wake_session) = {
        let _guard = lock_io(state)?;
        ensure_session_exists(state, session_id)?;
        let sess = state.load_authoritative_session(session_id).map_err(HttpError::internal)?;
        let valid_members: Vec<String> = sess.members.iter().map(|m| m.name.clone()).collect();
        let post = append_post(&sess.board_path(&state.paths), &author, &body.body, &valid_members)
            .map_err(HttpError::bad_request)?;
        (post, sess)
    };

    state.sse_hub.broadcast_board_post(session_id, &post);

    if body.wake {
        let bg_state = Arc::clone(state);
        let sid = session_id.to_string();
        let from_seq = post.seq;
        let _ = thread::Builder::new()
            .name(format!("aperture-wake-{sid}-{from_seq}"))
            .spawn(move || {
                let Ok(switcher) = bg_state.current_switcher() else { return };
                let Ok(ws) = SharedWorkspace::discover_or_load(&bg_state.paths, &wake_session.project_root) else {
                    return;
                };
                let outcome = dispatch_board_wakeups(
                    &bg_state.paths, &ws, &mut wake_session, &switcher,
                    &RotationOptions::default(), WakeupConfig::default(), from_seq,
                    &mut |member, ev| bg_state.sse_hub.broadcast_agent_event(&sid, member, ev),
                );
                if let Ok(report) = outcome {
                    for step in &report.steps {
                        bg_state.reconcile_member_turn(&wake_session, &step.member);
                    }
                    if let Ok(replies) = read_posts_since(&wake_session.board_path(&bg_state.paths), from_seq) {
                        for reply in &replies {
                            bg_state.sse_hub.broadcast_board_post(&sid, reply);
                        }
                    }
                    bg_state.sse_hub.broadcast_value(
                        &sid,
                        &json!({
                            "kind": "wakeup_completed", "session_id": sid, "member": "system",
                            "report": report, "event": { "type": "wakeup_completed", "report": report }
                        }),
                    );
                }
            });
    }

    Ok(HttpResponse::json(201, &json!({ "post": post, "wake": body.wake })))
}

fn handle_get_trace(state: &Arc<ServerState>, session_id: &str, req: &HttpRequest) -> Result<HttpResponse, HttpError> {
    ensure_session_exists(state, session_id)?;
    let turn_filter = req.query.get("turn").map(|s| s.trim()).filter(|s| !s.is_empty());
    let limit = parse_opt_query::<usize>(req, "limit")?;
    let events = read_trace_events(&state.paths.session_trace_file(session_id)).map_err(HttpError::internal)?;
    let formatted = format_trace_board(&events, turn_filter, limit);
    Ok(HttpResponse::json(200, &json!({ "events": events, "formatted": formatted })))
}

pub(crate) fn lock_io(state: &ServerState) -> Result<std::sync::MutexGuard<'_, ()>, HttpError> {
    state.session_io_lock.lock().map_err(|_| HttpError::internal("session lock poisoned"))
}

pub(crate) fn ensure_session_exists(state: &Arc<ServerState>, session_id: &str) -> Result<(), HttpError> {
    validate_safe_id(session_id, "session_id").map_err(HttpError::bad_request)?;
    if !state.paths.session_file(session_id).is_file() {
        return Err(HttpError::not_found(format!("session `{session_id}` not found")));
    }
    Ok(())
}

pub(crate) fn parse_opt_query<T: std::str::FromStr>(req: &HttpRequest, key: &str) -> Result<Option<T>, HttpError> {
    match req.query.get(key).map(|s| s.trim()).filter(|s| !s.is_empty()) {
        Some(raw) => raw
            .parse::<T>()
            .map(Some)
            .map_err(|_| HttpError::bad_request(format!("invalid `{key}` query value `{raw}`"))),
        None => Ok(None),
    }
}

pub(crate) fn clean_opt(opt: Option<String>) -> Option<String> {
    opt.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}
