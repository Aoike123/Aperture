//! 经济配额（`quota`）、共享白板（`board`）与本地控制面（`serve`）子命令。

use std::env;
use std::path::PathBuf;

use aperture_core::collab::{
    WakeupConfig, append_post, dispatch_board_wakeups, read_posts_since,
};
use aperture_core::economy::{EconomyLedger, SlotHealth};
use aperture_core::engine::event::AgentEvent;
use aperture_core::engine::rotate::RotationOptions;
use aperture_core::engine::switcher::{EngineSlot, StaticSwitcher};
use aperture_core::infra::git;
use aperture_core::infra::paths::{AperturePaths, now_epoch_secs};
use aperture_core::server::{ServerConfig, serve_blocking};
use aperture_core::session::Session;
use aperture_core::workspace::SharedWorkspace;

use crate::cli::next_val;

/// 处理 `aperture quota [list|clear <slot>]`。
pub fn handle_quota(paths: &AperturePaths, args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        None | Some("list") => {
            if args.len() > 1 {
                return Err("usage: aperture quota [list|clear <slot>]".to_string());
            }
            let ledger = EconomyLedger::load(paths)?;
            let records = ledger.records();
            if records.is_empty() {
                println!("no quota records recorded yet");
                return Ok(());
            }
            let now = now_epoch_secs();
            for rec in records {
                let status_label = match EngineSlot::parse(&rec.slot) {
                    Ok(slot) => match ledger.slot_health(&slot, now) {
                        SlotHealth::Healthy => "healthy".to_string(),
                        SlotHealth::Cooldown {
                            until_epoch_secs, ..
                        } => {
                            let rem = until_epoch_secs.saturating_sub(now);
                            format!("cooldown({rem}s)")
                        }
                        SlotHealth::AuthBlocked { .. } => "auth_blocked".to_string(),
                    },
                    Err(_) => "unknown".to_string(),
                };
                let err_tail = rec
                    .last_error
                    .as_deref()
                    .map(|e| format!("  last_error={e}"))
                    .unwrap_or_default();
                println!(
                    "{:<18} status={:<16} ok={} fail={} streak={} out_chars={}{}",
                    rec.slot,
                    status_label,
                    rec.completed_turns,
                    rec.failed_turns,
                    rec.consecutive_failures,
                    rec.total_output_chars,
                    err_tail
                );
            }
            Ok(())
        }
        Some("clear") => {
            if args.len() != 2 {
                return Err("usage: aperture quota clear <slot>".to_string());
            }
            let slot = EngineSlot::parse(&args[1])?;
            let mut ledger = EconomyLedger::load(paths)?;
            let cleared = ledger.clear_slot_block(paths, &slot)?;
            if cleared {
                println!("cleared cooldown/block state for `{}`", slot.key());
            } else {
                println!("slot `{}` had no active block or cooldown", slot.key());
            }
            Ok(())
        }
        Some(other) => Err(format!(
            "unknown `quota` action `{other}` (expected `list` or `clear <slot>`)"
        )),
    }
}

/// 处理 `aperture board <session_id> [read [--since <seq>] | post --from <member> [--wake] [--] <message>]`。
pub fn handle_board(paths: &AperturePaths, args: &[String]) -> Result<(), String> {
    let session_id = args.first().ok_or_else(|| {
        "usage: aperture board <session_id> [read [--since <seq>] | post --from <member> [--wake] [--] <message>]"
            .to_string()
    })?;
    let mut session = Session::load(paths, session_id)?;
    let board_path = session.board_path(paths);

    match args.get(1).map(String::as_str) {
        None | Some("read") => {
            let start_idx = if args.get(1).is_some() { 2 } else { 1 };
            let mut since = 0_u64;
            let mut i = start_idx;
            while i < args.len() {
                match args[i].as_str() {
                    "--since" => {
                        let raw = next_val(args, &mut i, "--since")?;
                        since = raw
                            .parse::<u64>()
                            .map_err(|_| format!("invalid --since sequence `{raw}`"))?;
                    }
                    flag => return Err(format!("unknown flag `{flag}`")),
                }
                i += 1;
            }
            let posts = read_posts_since(&board_path, since)?;
            if posts.is_empty() {
                println!("no board posts");
            } else {
                for p in posts {
                    let mentions = if p.mentions.is_empty() {
                        String::new()
                    } else {
                        format!(" (mentions: {})", p.mentions.join(","))
                    };
                    println!("#{} @{}{}: {}", p.seq, p.author, mentions, p.body);
                }
            }
            Ok(())
        }
        Some("post") => {
            let parsed = parse_board_post_args(&args[2..])?;
            let valid_members: Vec<String> =
                session.members.iter().map(|m| m.name.clone()).collect();
            let post = append_post(&board_path, &parsed.from, &parsed.message, &valid_members)?;
            println!(
                "posted #{} from @{} mentions={:?}",
                post.seq, post.author, post.mentions
            );

            if parsed.wake && !post.mentions.is_empty() {
                let ws = SharedWorkspace::discover_or_load(paths, &session.project_root)?;
                let switcher = StaticSwitcher::load_or_default(paths)?;
                let report = dispatch_board_wakeups(
                    paths,
                    &ws,
                    &mut session,
                    &switcher,
                    &RotationOptions::default(),
                    WakeupConfig::default(),
                    post.seq,
                    &mut |member, ev| {
                        if let AgentEvent::Warning { message } | AgentEvent::Error { message } = ev
                        {
                            eprintln!("[board:{member}] {message}");
                        }
                    },
                )?;
                println!(
                    "wakeups_executed: {}  halted_by_limit: {}",
                    report.steps.len(),
                    report.halted_by_limit
                );
            }
            Ok(())
        }
        Some(other) => Err(format!(
            "unknown `board` action `{other}` (expected `read` or `post`)"
        )),
    }
}

/// 处理 `aperture serve [--bind <host:port>] [--repo <path>] [--allow-remote]`。
pub fn handle_serve(paths: &AperturePaths, args: &[String]) -> Result<(), String> {
    let mut cfg = ServerConfig::default();
    let mut repo_arg: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--bind" => cfg.bind_addr = next_val(args, &mut i, "--bind")?.to_string(),
            "--repo" => repo_arg = Some(PathBuf::from(next_val(args, &mut i, "--repo")?)),
            "--allow-remote" => cfg.allow_remote = true,
            flag => return Err(format!("unknown flag `{flag}`")),
        }
        i += 1;
    }

    let default_repo = match repo_arg {
        Some(explicit) => Some(explicit),
        None => env::current_dir()
            .ok()
            .and_then(|cwd| git::repo_root(&cwd).ok()),
    };
    let switcher = StaticSwitcher::load_or_default(paths)?;
    serve_blocking(paths.clone(), default_repo, switcher, cfg)
}

#[derive(Debug, PartialEq, Eq)]
struct BoardPostArgs {
    from: String,
    wake: bool,
    message: String,
}

fn parse_board_post_args(args: &[String]) -> Result<BoardPostArgs, String> {
    let mut from: Option<String> = None;
    let mut wake = false;
    let mut msg_parts: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let token = args[i].as_str();
        if token == "--" {
            msg_parts.extend(args[i + 1..].iter().cloned());
            break;
        }
        match token {
            "--from" | "--author" => {
                from = Some(next_val(args, &mut i, "--from")?.to_string());
            }
            "--wake" => wake = true,
            other if other.starts_with('-') => return Err(format!("unknown flag `{other}`")),
            positional => msg_parts.push(positional.to_string()),
        }
        i += 1;
    }

    let author = from.ok_or_else(|| {
        "usage: aperture board <session_id> post --from <member> [--wake] [--] <message>"
            .to_string()
    })?;
    let message = msg_parts.join(" ");
    if message.trim().is_empty() {
        return Err(
            "usage: aperture board <session_id> post --from <member> [--wake] [--] <message>"
                .to_string(),
        );
    }
    Ok(BoardPostArgs {
        from: author,
        wake,
        message,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_board_post_flags_with_double_dash_message() {
        let raw: Vec<String> = ["--from", "lead", "--wake", "--", "@worker", "请处理模块"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let parsed = parse_board_post_args(&raw).unwrap();
        assert_eq!(parsed.from, "lead");
        assert!(parsed.wake);
        assert_eq!(parsed.message, "@worker 请处理模块");
    }
}
