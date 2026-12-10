//! 管理类子命令：工作空间（`ws`）、Worktree（`wt`）、会话（`session`）与启动预览（`launch-plan`）。

use std::path::PathBuf;

use aperture_core::engine::launch::prepare_launch;
use aperture_core::engine::switcher::{EngineSlot, RouteRequest, StaticSwitcher};
use aperture_core::infra::paths::AperturePaths;
use aperture_core::session::{Session, WorkspaceMode};
use aperture_core::workspace::SharedWorkspace;
use aperture_core::workspace::worktree::{self, AllocateOptions};

use crate::cli::{next_val, parse_repo_flag, parse_wt_alloc_flags, resolve_repo_or_cwd};

pub fn handle_ws(paths: &AperturePaths, args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("init") => {
            let mut repo: Option<PathBuf> = None;
            let mut add_dirs: Vec<PathBuf> = Vec::new();
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--repo" => repo = Some(PathBuf::from(next_val(args, &mut i, "--repo")?)),
                    "--add-dir" => {
                        add_dirs.push(PathBuf::from(next_val(args, &mut i, "--add-dir")?));
                    }
                    flag => return Err(format!("unknown flag `{flag}`")),
                }
                i += 1;
            }
            let target = resolve_repo_or_cwd(repo)?;
            let mut ws = SharedWorkspace::discover_or_load(paths, &target)?;
            for dir in add_dirs {
                ws.add_extra_dir(&dir)?;
            }
            let saved = ws.save(paths)?;
            println!("project_id: {}", ws.project_id);
            println!("project_root: {}", ws.project_root.display());
            if !ws.extra_dirs.is_empty() {
                println!("extra_dirs: {:?}", ws.extra_dirs);
            }
            println!("config: {}", saved.display());
            Ok(())
        }
        Some("add-dir") => {
            let dir = args
                .get(1)
                .ok_or_else(|| "usage: aperture ws add-dir <path> [--repo <path>]".to_string())?;
            let repo = parse_repo_flag(&args[2..])?;
            let mut ws = SharedWorkspace::discover_or_load(paths, &repo)?;
            ws.add_extra_dir(std::path::Path::new(dir))?;
            let saved = ws.save(paths)?;
            println!("project_id: {}", ws.project_id);
            println!("extra_dirs: {:?}", ws.extra_dirs);
            println!("config: {}", saved.display());
            Ok(())
        }
        other => Err(format!("unknown `ws` action `{}`", other.unwrap_or(""))),
    }
}

pub fn handle_wt(paths: &AperturePaths, args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("alloc") => {
            let (repo, opts) = parse_wt_alloc_flags(&args[1..])?;
            let ws = SharedWorkspace::discover_or_load(paths, &repo)?;
            let lease = worktree::allocate_worktree(paths, &ws, opts)?;
            println!("lease_id: {}", lease.lease_id);
            println!("worktree_dir: {}", lease.worktree_dir.display());
            println!("base_commit: {}", lease.base_commit);
            println!("included_dirty: {}", lease.included_dirty);
            println!("junctions: {:?}", lease.mounted_junctions);
            println!("copied: {:?}", lease.copied_paths);
            Ok(())
        }
        Some("list") => {
            let repo = parse_repo_flag(&args[1..])?;
            let ws = SharedWorkspace::discover_or_load(paths, &repo)?;
            let leases = worktree::list_worktrees(paths, &ws.project_id)?;
            if leases.is_empty() {
                println!("no active worktrees for {}", ws.project_id);
            } else {
                for l in leases {
                    println!(
                        "{}  dir={}  dirty={}  junctions={}",
                        l.lease_id,
                        l.worktree_dir.display(),
                        l.included_dirty,
                        l.mounted_junctions.join(",")
                    );
                }
            }
            Ok(())
        }
        Some("release") => {
            let lease_id = args
                .get(1)
                .ok_or_else(|| "usage: aperture wt release <lease_id> [--repo <path>]".to_string())?;
            let repo = parse_repo_flag(&args[2..])?;
            let ws = SharedWorkspace::discover_or_load(paths, &repo)?;
            worktree::release_worktree(paths, &ws.project_id, lease_id)?;
            println!("released worktree lease `{lease_id}`");
            Ok(())
        }
        other => Err(format!("unknown `wt` action `{}`", other.unwrap_or(""))),
    }
}

pub fn handle_session(paths: &AperturePaths, args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("create") => {
            let mut repo: Option<PathBuf> = None;
            let mut id: Option<String> = None;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--repo" => {
                        repo = Some(PathBuf::from(next_val(args, &mut i, "--repo")?));
                    }
                    "--id" => {
                        id = Some(next_val(args, &mut i, "--id")?.to_string());
                    }
                    flag => return Err(format!("unknown flag `{flag}`")),
                }
                i += 1;
            }
            let target_dir = resolve_repo_or_cwd(repo)?;
            let ws = SharedWorkspace::discover_or_load(paths, &target_dir)?;
            let session = Session::create(paths, &ws, id)?;
            println!("session_id: {}", session.session_id);
            println!("project_id: {}", session.project_id);
            println!("transcript_path: {}", session.transcript_path(paths).display());
            println!("trace_path: {}", session.trace_path(paths).display());
            Ok(())
        }
        Some("list") => {
            let sessions = Session::list(paths)?;
            if sessions.is_empty() {
                println!("no sessions found");
            } else {
                for s in sessions {
                    println!(
                        "{}  project={}  members={}",
                        s.session_id,
                        s.project_id,
                        s.members.len()
                    );
                }
            }
            Ok(())
        }
        Some("add-member") => {
            if args.len() < 3 {
                return Err(
                    "usage: aperture session add-member <session_id> <member> [--mode inherit|share] [--include-dirty]".to_string(),
                );
            }
            let session_id = &args[1];
            let member_name = &args[2];
            let mut mode = WorkspaceMode::Inherit;
            let mut include_dirty = None;
            let mut i = 3;
            while i < args.len() {
                match args[i].as_str() {
                    "--mode" => mode = WorkspaceMode::parse(next_val(args, &mut i, "--mode")?)?,
                    "--include-dirty" => include_dirty = Some(true),
                    flag => return Err(format!("unknown flag `{flag}`")),
                }
                i += 1;
            }
            let mut session = Session::load(paths, session_id)?;
            let ws = SharedWorkspace::discover_or_load(paths, &session.project_root)?;
            let member = session
                .add_member(
                    paths,
                    &ws,
                    member_name,
                    mode,
                    AllocateOptions {
                        lease_id: None,
                        include_dirty,
                    },
                )?
                .clone();
            println!("member: {}", member.name);
            println!("mode: {}", member.workspace_mode.as_str());
            if let Some(lease) = &member.lease_id {
                println!("lease_id: {lease}");
            }
            Ok(())
        }
        other => Err(format!("unknown `session` action `{}`", other.unwrap_or(""))),
    }
}

pub fn handle_launch_plan(paths: &AperturePaths, args: &[String]) -> Result<(), String> {
    if args.len() < 2 {
        return Err(
            "usage: aperture launch-plan <session_id> <member> [--engine pi|codex|agy|claude|cc|<engine:profile>]".to_string(),
        );
    }
    let session_id = &args[0];
    let member_name = &args[1];
    let mut preferred_slot: Option<EngineSlot> = None;
    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--engine" => {
                preferred_slot = Some(EngineSlot::parse(next_val(args, &mut i, "--engine")?)?);
            }
            flag => return Err(format!("unknown flag `{flag}`")),
        }
        i += 1;
    }

    let session = Session::load(paths, session_id)?;
    let ws = SharedWorkspace::discover_or_load(paths, &session.project_root)?;
    let switcher = StaticSwitcher::load_or_default(paths)?;
    let ctx = prepare_launch(
        paths,
        &ws,
        &session,
        member_name,
        &switcher,
        &RouteRequest {
            preferred_engine: preferred_slot.as_ref().map(|s| s.engine),
            preferred_profile: preferred_slot.map(|s| s.profile),
            model_override: None,
            member_name: member_name.to_string(),
        },
    )?;

    println!("session_id: {}", ctx.session_id);
    println!("member: {}", ctx.member_name);
    println!(
        "slot: {}:{}",
        ctx.target.engine.as_str(),
        ctx.target.profile_name
    );
    println!("binary: {}", ctx.target.binary_hint.display());
    println!("work_dir: {}", ctx.work_dir.display());
    if !ctx.extra_dirs.is_empty() {
        println!("extra_dirs: {:?}", ctx.extra_dirs);
    }
    println!("transcript_path: {}", session.transcript_path(paths).display());
    println!("trace_path: {}", session.trace_path(paths).display());
    println!(
        "native_session_id: {}",
        ctx.native_session_id.as_deref().unwrap_or("<new>")
    );
    for (k, v) in &ctx.env {
        println!("env {k}={v}");
    }
    Ok(())
}
