//! LaunchContext（统一启动契约）：将「场地 + 人手 + 场次」打包交给任意 CLI 适配器。

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::engine::switcher::{EngineSwitcher, EngineTarget, RouteRequest};
use crate::infra::paths::{AperturePaths, strip_verbatim_prefix};
use crate::session::model::{Session, WorkspaceMode};
use crate::workspace::shared::SharedWorkspace;
use crate::workspace::worktree;

/// 所有 CLI 适配器（`pi` / `codex` / `agy` 等）启动单轮执行时唯一消费的上下文契约。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchContext {
    pub session_id: String,
    pub member_name: String,
    pub project_id: String,
    pub workspace_mode: WorkspaceMode,
    /// 实际运行目录：`Inherit` 模式为主仓根目录，`Share` 模式为独占 Worktree 目录。
    pub work_dir: PathBuf,
    pub lease_id: Option<String>,
    /// 所属顶层会话的白板路径（`~/.aperture/sessions/<session_id>/board.jsonl`）。
    pub board_path: PathBuf,
    pub target: EngineTarget,
    /// 该成员在当前选中引擎上已绑定的原生会话 ID（用于 `resume` 续聊）。
    pub native_session_id: Option<String>,
    /// 合并后的环境变量（公共继承 Env + 引擎隔离 Env + Aperture 会话元变量）。
    pub env: BTreeMap<String, String>,
}

/// 组装 `SharedWorkspace` + `WorktreeLease/Inherit` + `Session` + `EngineSwitcher`，
/// 生成可直接用于拉起子进程的 [`LaunchContext`]。
pub fn prepare_launch(
    paths: &AperturePaths,
    ws: &SharedWorkspace,
    session: &Session,
    member_name: &str,
    switcher: &dyn EngineSwitcher,
    req: &RouteRequest,
) -> Result<LaunchContext, String> {
    if session.project_id != ws.project_id {
        return Err(format!(
            "session `{}` belongs to project `{}`, not `{}`",
            session.session_id, session.project_id, ws.project_id
        ));
    }

    let member = session
        .member(member_name)
        .ok_or_else(|| format!("member `{member_name}` not found in session `{}`", session.session_id))?;

    let work_dir = match member.workspace_mode {
        WorkspaceMode::Inherit => {
            if !ws.project_root.is_dir() {
                return Err(format!(
                    "project root does not exist: {}",
                    ws.project_root.display()
                ));
            }
            strip_verbatim_prefix(&ws.project_root)
        }
        WorkspaceMode::Share => {
            let lease_id = member.lease_id.as_deref().ok_or_else(|| {
                format!("share member `{member_name}` has no allocated worktree lease")
            })?;
            let lease = worktree::load_lease(paths, &ws.project_id, lease_id)?;
            if !lease.worktree_dir.is_dir() {
                return Err(format!(
                    "worktree directory missing for lease `{lease_id}`: {}",
                    lease.worktree_dir.display()
                ));
            }
            strip_verbatim_prefix(&lease.worktree_dir)
        }
    };

    let mut effective_req = req.clone();
    if effective_req.member_name.is_empty() {
        effective_req.member_name = member.name.clone();
    }
    if effective_req.preferred_profile.is_none() && effective_req.preferred_engine.is_none() {
        effective_req.preferred_profile = member.active_profile.clone();
    }

    let target = switcher.select(paths, &effective_req)?;
    let native_session_id = member
        .engine_bindings
        .get(target.engine.as_str())
        .cloned();
    let board_path = strip_verbatim_prefix(&session.board_path(paths));

    // 环境变量叠加顺序：项目公共 Env -> 引擎独立隔离 Env -> Aperture 会话元信息。
    let mut env = ws.inheritance.shared_env.clone();
    for (k, v) in &target.isolated_env {
        env.insert(k.clone(), v.clone());
    }
    env.insert("APERTURE_SESSION_ID".to_string(), session.session_id.clone());
    env.insert("APERTURE_MEMBER".to_string(), member.name.clone());
    env.insert("APERTURE_PROJECT_ID".to_string(), ws.project_id.clone());
    env.insert(
        "APERTURE_BOARD_PATH".to_string(),
        board_path.to_string_lossy().into_owned(),
    );

    Ok(LaunchContext {
        session_id: session.session_id.clone(),
        member_name: member.name.clone(),
        project_id: ws.project_id.clone(),
        workspace_mode: member.workspace_mode,
        work_dir,
        lease_id: member.lease_id.clone(),
        board_path,
        target,
        native_session_id,
        env,
    })
}
