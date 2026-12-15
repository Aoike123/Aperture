//! Studio 配置与会话生命周期扩展路由（`routes_studio.rs`）：
//! 负责全局槽位配置热重载（`GET|PUT /api/config`）、额度冷却解锁与用量查询（`/api/economy/*`）、
//! 便携 Markdown 技能管理（`/api/skills*`）、工作区附加目录、成员移除、线程重命名与删除，
//! 并将 M4 展台与目录浏览请求分发给 `routes_stage`。

use std::fs;
use std::path::Path;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::json;

use crate::collab::{list_skills, skills_dir};
use crate::economy::EconomyLedger;
use crate::engine::switcher::{
    ApertureConfig, EngineProfile, EngineSlot, EngineSwitcher, StaticSwitcher,
};
use crate::infra::paths::{atomic_write_text_file, strip_verbatim_prefix, validate_safe_id};
use crate::infra::trace::TraceConfig;
use crate::server::http::{HttpError, HttpRequest, HttpResponse};
use crate::server::routes::{clean_opt, ensure_session_exists, lock_io, parse_opt_query};
use crate::server::{ServerState, routes_stage};
use crate::session::Session;
use crate::workspace::SharedWorkspace;

const DEFAULT_USAGE_LIMIT: usize = 40;
const MAX_USAGE_LIMIT: usize = 500;

/// 尝试匹配并处理 Studio、目录浏览与 M4 展台路由；未命中时返回 `None` 交给基础路由继续匹配。
pub(crate) fn try_dispatch_studio(
    state: &Arc<ServerState>,
    req: &HttpRequest,
    segments: &[&str],
) -> Option<Result<HttpResponse, HttpError>> {
    match (req.method.as_str(), segments) {
        ("GET", ["api", "config"]) => Some(handle_get_config(state)),
        ("PUT", ["api", "config"]) => Some(handle_put_config(state, req)),
        ("GET", ["api", "fs", "dirs"]) => Some(routes_stage::handle_list_fs_dirs(req)),
        ("POST", ["api", "economy", "clear"]) => Some(handle_economy_clear(state, req)),
        ("GET", ["api", "economy", "usage"]) => Some(handle_economy_usage(state, req)),
        ("GET", ["api", "skills"]) => Some(handle_list_skills(state)),
        ("GET", ["api", "skills", name]) => Some(handle_get_skill(state, name)),
        ("PUT", ["api", "skills", name]) => Some(handle_put_skill(state, name, req)),
        ("DELETE", ["api", "skills", name]) => Some(handle_delete_skill(state, name)),
        ("POST", ["api", "sessions", id, "workspace-dirs"]) => {
            Some(handle_add_workspace_dir(state, id, req))
        }
        ("DELETE", ["api", "sessions", id, "members", member]) => {
            Some(handle_remove_member(state, id, member, req))
        }
        ("GET", ["api", "sessions", id, "deliverables"]) => {
            Some(routes_stage::handle_get_deliverables(state, id))
        }
        ("GET", ["api", "sessions", id, "annotations"]) => {
            Some(routes_stage::handle_get_annotations(state, id))
        }
        ("POST", ["api", "sessions", id, "annotations"]) => {
            Some(routes_stage::handle_post_annotation(state, id, req))
        }
        (_, ["api", "config" | "skills"])
        | (_, ["api", "fs", "dirs"])
        | (_, ["api", "economy", "clear" | "usage"])
        | (_, ["api", "skills", _])
        | (_, ["api", "sessions", _, "workspace-dirs" | "deliverables" | "annotations"])
        | (_, ["api", "sessions", _, "members", _]) => {
            Some(Err(HttpError::method_not_allowed(format!(
                "method `{}` not allowed on `{}`",
                req.method, req.path
            ))))
        }
        _ => None,
    }
}

fn handle_get_config(state: &Arc<ServerState>) -> Result<HttpResponse, HttpError> {
    let switcher = state.current_switcher().map_err(HttpError::internal)?;
    let default_order: Vec<String> = switcher
        .default_order()
        .iter()
        .map(EngineSlot::key)
        .collect();
    Ok(HttpResponse::json(
        200,
        &json!({
            "config_path": state.paths.config_file().display().to_string(),
            "default_order": default_order,
            "trace_enabled": switcher.trace_enabled(),
            "profiles": switcher.profiles(),
        }),
    ))
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
struct PutConfigReq {
    #[serde(default)]
    default_order: Vec<EngineSlot>,
    #[serde(default = "default_true")]
    trace_enabled: bool,
    #[serde(default)]
    profiles: Vec<EngineProfile>,
}

fn handle_put_config(
    state: &Arc<ServerState>,
    req: &HttpRequest,
) -> Result<HttpResponse, HttpError> {
    let body: PutConfigReq = req.json()?;
    let mut cleaned_profiles = Vec::with_capacity(body.profiles.len());
    for mut p in body.profiles {
        let name = p.name.trim().to_string();
        validate_safe_id(&name, "profile").map_err(HttpError::bad_request)?;
        p.name = name;
        p.binary = p
            .binary
            .filter(|b| !b.to_string_lossy().trim().is_empty())
            .map(|b| strip_verbatim_prefix(&b));
        p.model = clean_opt(p.model);
        cleaned_profiles.push(p);
    }

    let cfg = ApertureConfig {
        default_order: body.default_order,
        trace: TraceConfig {
            enabled: body.trace_enabled,
        },
        profiles: cleaned_profiles,
    };
    let toml_text = toml::to_string_pretty(&cfg)
        .map_err(|e| HttpError::bad_request(format!("failed to serialize config.toml: {e}")))?;

    let _guard = lock_io(state)?;
    atomic_write_text_file(&state.paths.config_file(), &toml_text)
        .map_err(HttpError::internal)?;
    let reloaded =
        StaticSwitcher::load_or_default(&state.paths).map_err(HttpError::bad_request)?;
    let profiles_count = reloaded.profiles().len();
    state
        .replace_switcher(reloaded)
        .map_err(HttpError::internal)?;

    Ok(HttpResponse::json(
        200,
        &json!({ "ok": true, "profiles_count": profiles_count }),
    ))
}

#[derive(Debug, Deserialize)]
struct ClearQuotaReq {
    slot: String,
}

fn handle_economy_clear(
    state: &Arc<ServerState>,
    req: &HttpRequest,
) -> Result<HttpResponse, HttpError> {
    let body: ClearQuotaReq = req.json()?;
    let slot = EngineSlot::parse(body.slot.trim()).map_err(HttpError::bad_request)?;

    let _guard = lock_io(state)?;
    let mut ledger = EconomyLedger::load(&state.paths).map_err(HttpError::internal)?;
    let cleared = ledger
        .clear_slot_block(&state.paths, &slot)
        .map_err(HttpError::internal)?;

    Ok(HttpResponse::json(
        200,
        &json!({ "ok": true, "slot": slot.key(), "cleared": cleared }),
    ))
}

fn handle_economy_usage(
    state: &Arc<ServerState>,
    req: &HttpRequest,
) -> Result<HttpResponse, HttpError> {
    let limit = parse_opt_query::<usize>(req, "limit")?
        .unwrap_or(DEFAULT_USAGE_LIMIT)
        .min(MAX_USAGE_LIMIT);
    let entries =
        EconomyLedger::read_recent_usage(&state.paths, limit).map_err(HttpError::internal)?;
    Ok(HttpResponse::json(200, &json!({ "entries": entries })))
}

fn normalize_skill_stem(raw_name: &str) -> Result<&str, HttpError> {
    let trimmed = raw_name.trim();
    let stem = trimmed.strip_suffix(".md").unwrap_or(trimmed);
    validate_safe_id(stem, "skill").map_err(HttpError::bad_request)?;
    Ok(stem)
}

fn handle_list_skills(state: &Arc<ServerState>) -> Result<HttpResponse, HttpError> {
    let names = list_skills(&state.paths).map_err(HttpError::internal)?;
    let base = skills_dir(&state.paths);
    let items: Vec<serde_json::Value> = names
        .into_iter()
        .map(|name| {
            let path = base.join(format!("{name}.md")).display().to_string();
            json!({ "name": name, "path": path })
        })
        .collect();
    Ok(HttpResponse::json(200, &json!({ "skills": items })))
}

fn handle_get_skill(state: &Arc<ServerState>, raw_name: &str) -> Result<HttpResponse, HttpError> {
    let stem = normalize_skill_stem(raw_name)?;
    let file = skills_dir(&state.paths).join(format!("{stem}.md"));
    if !file.is_file() {
        return Err(HttpError::not_found(format!("skill `{stem}` not found")));
    }
    let content = fs::read_to_string(&file)
        .map_err(|e| HttpError::internal(format!("failed reading skill `{stem}`: {e}")))?;
    Ok(HttpResponse::json(
        200,
        &json!({ "name": stem, "content": content, "path": file.display().to_string() }),
    ))
}

#[derive(Debug, Deserialize)]
struct PutSkillReq {
    content: String,
}

fn handle_put_skill(
    state: &Arc<ServerState>,
    raw_name: &str,
    req: &HttpRequest,
) -> Result<HttpResponse, HttpError> {
    let stem = normalize_skill_stem(raw_name)?;
    let body: PutSkillReq = req.json()?;
    if body.content.trim().is_empty() {
        return Err(HttpError::bad_request("skill `content` cannot be empty"));
    }
    let file = skills_dir(&state.paths).join(format!("{stem}.md"));
    atomic_write_text_file(&file, &body.content).map_err(HttpError::internal)?;
    Ok(HttpResponse::json(
        200,
        &json!({ "ok": true, "name": stem, "path": file.display().to_string() }),
    ))
}

fn handle_delete_skill(
    state: &Arc<ServerState>,
    raw_name: &str,
) -> Result<HttpResponse, HttpError> {
    let stem = normalize_skill_stem(raw_name)?;
    let file = skills_dir(&state.paths).join(format!("{stem}.md"));
    if !file.is_file() {
        return Err(HttpError::not_found(format!("skill `{stem}` not found")));
    }
    fs::remove_file(&file)
        .map_err(|e| HttpError::internal(format!("failed removing skill `{stem}`: {e}")))?;
    Ok(HttpResponse::json(200, &json!({ "ok": true, "name": stem })))
}

#[derive(Debug, Deserialize)]
struct AddWorkspaceDirReq {
    add_dir: String,
}

fn handle_add_workspace_dir(
    state: &Arc<ServerState>,
    session_id: &str,
    req: &HttpRequest,
) -> Result<HttpResponse, HttpError> {
    let body: AddWorkspaceDirReq = req.json()?;
    let trimmed = body.add_dir.trim();
    if trimmed.is_empty() {
        return Err(HttpError::bad_request("`add_dir` path cannot be empty"));
    }

    let _guard = lock_io(state)?;
    ensure_session_exists(state, session_id)?;
    let session = state
        .load_authoritative_session(session_id)
        .map_err(HttpError::internal)?;
    let mut ws = SharedWorkspace::discover_or_load(&state.paths, &session.project_root)
        .map_err(HttpError::bad_request)?;
    ws.add_extra_dir(Path::new(trimmed))
        .map_err(HttpError::bad_request)?;
    ws.save(&state.paths).map_err(HttpError::internal)?;
    let extra_dirs: Vec<String> = ws
        .extra_dirs
        .iter()
        .map(|p| p.display().to_string())
        .collect();

    Ok(HttpResponse::json(
        200,
        &json!({ "ok": true, "extra_dirs": extra_dirs }),
    ))
}

fn handle_remove_member(
    state: &Arc<ServerState>,
    session_id: &str,
    member_name: &str,
    req: &HttpRequest,
) -> Result<HttpResponse, HttpError> {
    let member_trimmed = member_name.trim();
    validate_safe_id(member_trimmed, "member").map_err(HttpError::bad_request)?;
    let release = req
        .query
        .get("release")
        .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "false" | "0" | "no"))
        .unwrap_or(true);

    state
        .cancel_registry
        .cancel(session_id, Some(member_trimmed));

    let _guard = lock_io(state)?;
    ensure_session_exists(state, session_id)?;
    let mut session = state
        .load_authoritative_session(session_id)
        .map_err(HttpError::internal)?;
    if session.member(member_trimmed).is_none() {
        return Err(HttpError::not_found(format!(
            "member `{member_trimmed}` not found in session `{session_id}`"
        )));
    }
    session
        .remove_member(&state.paths, member_trimmed, release)
        .map_err(HttpError::bad_request)?;
    state.record_authoritative_session(&session);

    Ok(HttpResponse::json(
        200,
        &json!({ "ok": true, "session": session }),
    ))
}

#[derive(Debug, Default, Deserialize)]
struct RenameSessionReq {
    title: Option<String>,
}

/// `PUT /api/sessions/<id>`：更新或清空会话可读标题。
pub(crate) fn handle_rename_session(
    state: &Arc<ServerState>,
    session_id: &str,
    req: &HttpRequest,
) -> Result<HttpResponse, HttpError> {
    let body: RenameSessionReq = req.json_or_default()?;
    let _guard = lock_io(state)?;
    ensure_session_exists(state, session_id)?;
    let mut session = state
        .load_authoritative_session(session_id)
        .map_err(HttpError::internal)?;
    session
        .set_title(&state.paths, body.title)
        .map_err(HttpError::internal)?;
    state.record_authoritative_session(&session);
    Ok(HttpResponse::json(
        200,
        &json!({ "ok": true, "session": session }),
    ))
}

/// `DELETE /api/sessions/<id>`：强杀该会话全部活跃进程树、释放关联 Worktree 租约并移除会话目录。
pub(crate) fn handle_delete_session(
    state: &Arc<ServerState>,
    session_id: &str,
) -> Result<HttpResponse, HttpError> {
    validate_safe_id(session_id, "session_id").map_err(HttpError::bad_request)?;
    state.cancel_registry.cancel(session_id, None);
    let _guard = lock_io(state)?;
    let deleted = Session::delete(&state.paths, session_id).map_err(HttpError::internal)?;
    state.purge_cached_session(session_id);
    Ok(HttpResponse::json(
        200,
        &json!({ "ok": true, "deleted": deleted }),
    ))
}
