//! Aperture 极薄命令行入口：将工作空间、Worktree 合流、会话、共享白板、算力配额、多引擎执行与本地控制面分发到子模块。

mod cli;

use std::env;
use std::process;

use aperture_core::infra::paths::AperturePaths;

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

    if args[0] == "internal" {
        return cli::setup::handle_internal(&args[1..]);
    }
    if args[0] == "setup" {
        return cli::setup::handle_setup(&args[1..]);
    }

    let paths = AperturePaths::resolve()?;
    match args[0].as_str() {
        "ws" => cli::manage::handle_ws(&paths, &args[1..]),
        "wt" => cli::manage::handle_wt(&paths, &args[1..]),
        "session" => cli::manage::handle_session(&paths, &args[1..]),
        "trace" => cli::trace::handle_trace(&paths, &args[1..]),
        "quota" => cli::ops::handle_quota(&paths, &args[1..]),
        "board" => cli::ops::handle_board(&paths, &args[1..]),
        "serve" => cli::ops::handle_serve(&paths, &args[1..]),
        "launch-plan" => cli::manage::handle_launch_plan(&paths, &args[1..]),
        "run" => cli::run::handle_run(&paths, &args[1..]),
        other => Err(format!("unknown subcommand `{other}` (run `--help`)")),
    }
}

fn print_usage() {
    println!(
        "\nUsage:\n  \
         aperture run [--repo <path>] [--session <id>] [--member <name>] [--mode inherit|share]\n               \
                      [--engine pi|codex|agy|claude|cc|auto|<engine:profile>] [--profile <name>]\n               \
                      [--fallback <slot1,slot2,...>] [--skill <name_or_path>]...\n               \
                      [--no-context] [--no-trace] [--model <model>] [--thinking <level>]\n               \
                      [--timeout <secs>] [--include-dirty] [--] <prompt>\n  \
         aperture serve [--bind <host:port>] [--repo <path>] [--allow-remote]\n  \
         aperture quota [list|clear <slot>]\n  \
         aperture board <session_id> [read [--since <seq>] | post --from <member> [--wake] [--] <message>]\n  \
         aperture trace <session_id> [--turn <turn_id>] [--limit <n>] [--json]\n  \
         aperture setup agy-bridge [--status|--uninstall]\n  \
         aperture ws init [--repo <path>] [--add-dir <path>]...\n  \
         aperture ws add-dir <path> [--repo <path>]\n  \
         aperture wt alloc [--repo <path>] [--id <lease_id>] [--include-dirty]\n  \
         aperture wt list [--repo <path>]\n  \
         aperture wt diff <lease_id> [--repo <path>]\n  \
         aperture wt merge-check <lease_id> [--repo <path>] [--allow <rel_prefix>]...\n  \
         aperture wt merge <lease_id> [--repo <path>] [--allow <rel_prefix>]... [--release]\n  \
         aperture wt release <lease_id> [--repo <path>]\n  \
         aperture session create [--repo <path>] [--id <session_id>]\n  \
         aperture session list\n  \
         aperture session add-member <session_id> <member> [--mode inherit|share] [--include-dirty]\n  \
         aperture launch-plan <session_id> <member> [--engine pi|codex|agy|claude|cc|<engine:profile>]"
    );
}
