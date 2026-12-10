//! Aperture 极薄命令行入口：支持工作空间/Worktree/会话测试以及 `aperture run` 单引擎实跑。

use std::env;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process;
use std::time::Duration;

use aperture_core::engine::event::{AgentEvent, RunOptions, TurnStatus};
use aperture_core::engine::launch::prepare_launch;
use aperture_core::engine::pi::run_pi_turn_with_hook;
use aperture_core::engine::switcher::{EngineKind, RouteRequest, StaticSwitcher};
use aperture_core::infra::paths::AperturePaths;
use aperture_core::infra::process::{clear_ctrlc_cancel, install_ctrlc_cancel};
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
        "run" => handle_run(&paths, &args[1..]),
        other => Err(format!("unknown subcommand `{other}` (run `--help`)")),
    }
}

fn print_usage() {
    println!(
        "\nUsage:\n  \
         aperture run [--repo <path>] [--session <id>] [--member <name>] [--mode inherit|share]\n               \
                      [--engine pi] [--model <model>] [--thinking <level>] [--timeout <secs>]\n               \
                      [--include-dirty] [--] <prompt>\n  \
         aperture ws init [--repo <path>] [--add-dir <path>]...\n  \
         aperture ws add-dir <path> [--repo <path>]\n  \
         aperture wt alloc [--repo <path>] [--id <lease_id>] [--include-dirty]\n  \
         aperture wt list [--repo <path>]\n  \
         aperture wt release <lease_id> [--repo <path>]\n  \
         aperture session create [--repo <path>] [--id <session_id>]\n  \
         aperture session list\n  \
         aperture session add-member <session_id> <member> [--mode inherit|share] [--include-dirty]\n  \
         aperture launch-plan <session_id> <member> [--engine pi|codex|agy]"
    );
}

fn handle_run(paths: &AperturePaths, args: &[String]) -> Result<(), String> {
    let parsed = parse_run_args(args)?;
    let target_dir = resolve_repo_or_cwd(parsed.repo)?;
    let ws = SharedWorkspace::discover_or_load(paths, &target_dir)?;

    // 若指定了已有 session_id 则加载续聊；否则新建顶层会话。
    let mut session = match &parsed.session_id {
        Some(id) if paths.session_file(id).is_file() => Session::load(paths, id)?,
        Some(id) => Session::create(paths, &ws, Some(id.clone()))?,
        None => Session::create(paths, &ws, None)?,
    };

    if session.member(&parsed.member_name).is_none() {
        session.add_member(
            paths,
            &ws,
            &parsed.member_name,
            parsed.mode,
            AllocateOptions {
                lease_id: None,
                include_dirty: parsed.include_dirty,
            },
        )?;
    }

    let switcher = StaticSwitcher::default_tier1();
    let ctx = prepare_launch(
        paths,
        &ws,
        &session,
        &parsed.member_name,
        &switcher,
        &RouteRequest {
            preferred_engine: Some(parsed.engine),
            preferred_profile: None,
            model_override: parsed.model.clone(),
            member_name: parsed.member_name.clone(),
        },
    )?;

    if ctx.target.engine != EngineKind::Pi {
        return Err(format!(
            "engine `{}` execution is scheduled for M1 (currently `pi` is wired in M0b)",
            ctx.target.engine.as_str()
        ));
    }

    let run_opts = RunOptions {
        prompt: parsed.prompt,
        model_override: parsed.model,
        thinking_level: parsed.thinking,
        timeout: parsed.timeout_secs.map(Duration::from_secs),
        extra_args: Vec::new(),
    };

    let mut ui = StreamPrinter::default();
    let res = run_pi_turn_with_hook(&ctx, &run_opts, install_ctrlc_cancel, &mut |ev| {
        ui.on_event(ev);
    });
    clear_ctrlc_cancel();
    ui.finish();

    let result = res?;
    session.record_engine_run(
        paths,
        &parsed.member_name,
        ctx.target.engine.as_str(),
        &ctx.target.profile_name,
        result.native_session_id.as_deref(),
    )?;

    eprintln!(
        "\n[aperture] status={} session={} member={} engine={}:{} work_dir={} native_id={}",
        result.status.as_str(),
        session.session_id,
        parsed.member_name,
        ctx.target.engine.as_str(),
        ctx.target.profile_name,
        ctx.work_dir.display(),
        result.native_session_id.as_deref().unwrap_or("-")
    );

    if result.status == TurnStatus::Completed {
        Ok(())
    } else {
        Err(result
            .error_message
            .unwrap_or_else(|| format!("turn ended with status `{}`", result.status.as_str())))
    }
}

#[derive(Default)]
struct StreamPrinter {
    in_thinking: bool,
    streamed_any_text: bool,
}

impl StreamPrinter {
    fn on_event(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::SessionReady {
                engine,
                native_session_id,
            } => {
                self.close_thinking_line();
                eprintln!("[session] engine={} id={native_session_id}", engine.as_str());
            }
            AgentEvent::ThinkingDelta { text } => {
                if !self.in_thinking {
                    eprint!("[thinking] ");
                    self.in_thinking = true;
                }
                eprint!("{text}");
                let _ = io::stderr().flush();
            }
            AgentEvent::TextDelta { text } => {
                self.close_thinking_line();
                self.streamed_any_text = true;
                print!("{text}");
                let _ = io::stdout().flush();
            }
            AgentEvent::ToolStart {
                tool_name,
                args_summary,
                ..
            } => {
                self.close_thinking_line();
                eprintln!("\n[tool:start] {tool_name} {args_summary}");
            }
            AgentEvent::ToolEnd {
                tool_name,
                is_error,
                duration_ms,
                ..
            } => {
                self.close_thinking_line();
                let ms = duration_ms.map(|d| format!(" ({d}ms)")).unwrap_or_default();
                eprintln!("[tool:end] {tool_name} error={is_error}{ms}");
            }
            AgentEvent::Retry {
                attempt, message, ..
            } => {
                self.close_thinking_line();
                eprintln!("[retry #{attempt}] {message}");
            }
            AgentEvent::Warning { message } => {
                self.close_thinking_line();
                eprintln!("[warn] {message}");
            }
            AgentEvent::Error { message } => {
                self.close_thinking_line();
                eprintln!("[error] {message}");
            }
            AgentEvent::TurnCompleted { final_text, .. } => {
                self.close_thinking_line();
                if !self.streamed_any_text && !final_text.is_empty() {
                    println!("{final_text}");
                } else if self.streamed_any_text {
                    println!();
                }
            }
            AgentEvent::ToolUpdate { .. } => {}
        }
    }

    fn close_thinking_line(&mut self) {
        if self.in_thinking {
            eprintln!();
            self.in_thinking = false;
        }
    }

    fn finish(&mut self) {
        self.close_thinking_line();
    }
}

struct RunArgs {
    repo: Option<PathBuf>,
    session_id: Option<String>,
    member_name: String,
    mode: WorkspaceMode,
    engine: EngineKind,
    model: Option<String>,
    thinking: Option<String>,
    timeout_secs: Option<u64>,
    include_dirty: Option<bool>,
    prompt: String,
}

fn parse_run_args(args: &[String]) -> Result<RunArgs, String> {
    let mut out = RunArgs {
        repo: None,
        session_id: None,
        member_name: "main".to_string(),
        mode: WorkspaceMode::Share,
        engine: EngineKind::Pi,
        model: None,
        thinking: None,
        timeout_secs: None,
        include_dirty: None,
        prompt: String::new(),
    };
    let mut prompt_parts = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            prompt_parts.extend(args[i + 1..].iter().cloned());
            break;
        }
        match arg {
            "--repo" => out.repo = Some(PathBuf::from(next_val(args, &mut i, "--repo")?)),
            "--session" => out.session_id = Some(next_val(args, &mut i, "--session")?.to_string()),
            "--member" => out.member_name = next_val(args, &mut i, "--member")?.to_string(),
            "--mode" => out.mode = WorkspaceMode::parse(next_val(args, &mut i, "--mode")?)?,
            "--engine" => out.engine = EngineKind::parse(next_val(args, &mut i, "--engine")?)?,
            "--model" => out.model = Some(next_val(args, &mut i, "--model")?.to_string()),
            "--thinking" => out.thinking = Some(next_val(args, &mut i, "--thinking")?.to_string()),
            "--timeout" => {
                let raw = next_val(args, &mut i, "--timeout")?;
                let secs = raw
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --timeout seconds `{raw}`"))?;
                out.timeout_secs = Some(secs);
            }
            "--include-dirty" => out.include_dirty = Some(true),
            other if other.starts_with('-') => return Err(format!("unknown flag `{other}`")),
            positional => prompt_parts.push(positional.to_string()),
        }
        i += 1;
    }
    out.prompt = prompt_parts.join(" ");
    if out.prompt.trim().is_empty() {
        return Err("usage: aperture run [options] [--] <prompt>".to_string());
    }
    Ok(out)
}

fn handle_ws(paths: &AperturePaths, args: &[String]) -> Result<(), String> {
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
            model_override: None,
            member_name: member_name.to_string(),
        },
    )?;

    println!("session_id: {}", ctx.session_id);
    println!("member: {}", ctx.member_name);
    println!("engine: {} (profile={})", ctx.target.engine.as_str(), ctx.target.profile_name);
    println!("binary: {}", ctx.target.binary_hint.display());
    println!("work_dir: {}", ctx.work_dir.display());
    if !ctx.extra_dirs.is_empty() {
        println!("extra_dirs: {:?}", ctx.extra_dirs);
    }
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
