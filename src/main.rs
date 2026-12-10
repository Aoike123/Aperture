//! Aperture 极薄命令行入口：现阶段用于实测公共工作空间、Worktree 分配及多引擎切换契约。

use std::env;
use std::path::PathBuf;
use std::process;

use aperture_core::engine::launch::prepare_launch;
use aperture_core::engine::switcher::{EngineKind, RouteRequest, StaticSwitcher};
use aperture_core::infra::paths::AperturePaths;
use aperture_core::session::{Session, WorkspaceMode};
use aperture_core::workspace::SharedWorkspace;
use aperture_core::workspace::worktree::{self, AllocateOptions};

fn main() {
    if let Err(err) = run() {
        eprintln!("error: {err}");
        process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() {
        println!("{}", aperture_core::greeting());
        print_usage();
        return Ok(());
    }
    if args[0] == "--help" || args[0] == "-h" || args[0] == "help" {
        print_usage();
        return Ok(());
    }

    let paths = AperturePaths::resolve()?;
    match args[0].as_str() {
        "ws" => handle_ws(&paths, &args[1..]),
        "wt" => handle_wt(&paths, &args[1..]),
        "session" => handle_session(&paths, &args[1..]),
        "launch-plan" => handle_launch_plan(&paths, &args[1..]),
        other => Err(format!("unknown subcommand `{other}` (run `--help`)")),
    }
}

fn print_usage() {
    println!(
        "\nUsage:\n  \
         aperture ws init [--repo <path>]\n  \
         aperture wt alloc [--repo <path>] [--id <lease_id>] [--include-dirty]\n  \
         aperture wt list [--repo <path>]\n  \
         aperture wt release <lease_id> [--repo <path>]\n  \
         aperture session create [--repo <path>] [--id <session_id>]\n  \
         aperture session list\n  \
         aperture session add-member <session_id> <member> [--mode inherit|share] [--include-dirty]\n  \
         aperture launch-plan <session_id> <member> [--engine pi|codex|agy]"
    );
}

fn handle_ws(paths: &AperturePaths, args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("init") => {
            let repo = parse_repo_flag(&args[1..])?;
            let ws = SharedWorkspace::discover_or_load(paths, &repo)?;
            let saved = ws.save(paths)?;
            println!("project_id: {}", ws.project_id);
            println!("project_root: {}", ws.project_root.display());
            println!("config: {}", saved.display());
            Ok(())
        }
        other => Err(format!("unknown `ws` action `{}`", other.unwrap_or(""))),
    }
}

fn handle_wt(paths: &AperturePaths, args: &[String]) -> Result<(), String> {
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

fn handle_session(paths: &AperturePaths, args: &[String]) -> Result<(), String> {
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
            println!("board_path: {}", session.board_path(paths).display());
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

fn handle_launch_plan(paths: &AperturePaths, args: &[String]) -> Result<(), String> {
    if args.len() < 2 {
        return Err(
            "usage: aperture launch-plan <session_id> <member> [--engine pi|codex|agy]".to_string(),
        );
    }
    let session_id = &args[0];
    let member_name = &args[1];
    let mut preferred_engine = None;
    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--engine" => {
                preferred_engine = Some(EngineKind::parse(next_val(args, &mut i, "--engine")?)?);
            }
            flag => return Err(format!("unknown flag `{flag}`")),
        }
        i += 1;
    }

    let session = Session::load(paths, session_id)?;
    let ws = SharedWorkspace::discover_or_load(paths, &session.project_root)?;
    let switcher = StaticSwitcher::default_tier1();
    let ctx = prepare_launch(
        paths,
        &ws,
        &session,
        member_name,
        &switcher,
        &RouteRequest {
            preferred_engine,
            preferred_profile: None,
            member_name: member_name.to_string(),
        },
    )?;

    println!("session_id: {}", ctx.session_id);
    println!("member: {}", ctx.member_name);
    println!("engine: {} (profile={})", ctx.target.engine.as_str(), ctx.target.profile_name);
    println!("binary: {}", ctx.target.binary_hint.display());
    println!("work_dir: {}", ctx.work_dir.display());
    println!("board_path: {}", ctx.board_path.display());
    println!(
        "native_session_id: {}",
        ctx.native_session_id.as_deref().unwrap_or("<new>")
    );
    for (k, v) in &ctx.env {
        println!("env {k}={v}");
    }
    Ok(())
}

fn parse_repo_flag(args: &[String]) -> Result<PathBuf, String> {
    let mut repo = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--repo" => repo = Some(PathBuf::from(next_val(args, &mut i, "--repo")?)),
            flag => return Err(format!("unknown flag `{flag}`")),
        }
        i += 1;
    }
    resolve_repo_or_cwd(repo)
}

fn parse_wt_alloc_flags(args: &[String]) -> Result<(PathBuf, AllocateOptions), String> {
    let mut repo = None;
    let mut opts = AllocateOptions::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--repo" => repo = Some(PathBuf::from(next_val(args, &mut i, "--repo")?)),
            "--id" => opts.lease_id = Some(next_val(args, &mut i, "--id")?.to_string()),
            "--include-dirty" => opts.include_dirty = Some(true),
            flag => return Err(format!("unknown flag `{flag}`")),
        }
        i += 1;
    }
    Ok((resolve_repo_or_cwd(repo)?, opts))
}

fn resolve_repo_or_cwd(repo: Option<PathBuf>) -> Result<PathBuf, String> {
    match repo {
        Some(p) => Ok(p),
        None => env::current_dir().map_err(|e| format!("failed to read cwd: {e}")),
    }
}

fn next_val<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str, String> {
    *i += 1;
    args.get(*i)
        .map(String::as_str)
        .ok_or_else(|| format!("missing value for `{flag}`"))
}
