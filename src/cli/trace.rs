//! `aperture trace` 子命令：按轮次展示或导出 DSH 风格的运行轨迹看板。

use aperture_core::infra::paths::AperturePaths;
use aperture_core::infra::trace::{format_trace_board, read_trace_events};
use aperture_core::session::Session;

use crate::cli::next_val;

pub fn handle_trace(paths: &AperturePaths, args: &[String]) -> Result<(), String> {
    let session_id = args
        .first()
        .ok_or_else(|| "usage: aperture trace <session_id> [--turn <turn_id>] [--limit <n>] [--json]".to_string())?;

    let mut turn_filter: Option<String> = None;
    let mut limit: Option<usize> = None;
    let mut as_json = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--turn" => turn_filter = Some(next_val(args, &mut i, "--turn")?.to_string()),
            "--limit" => {
                let raw = next_val(args, &mut i, "--limit")?;
                let parsed = raw
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --limit count `{raw}`"))?;
                limit = Some(parsed);
            }
            "--json" => as_json = true,
            flag => return Err(format!("unknown flag `{flag}`")),
        }
        i += 1;
    }

    let session = Session::load(paths, session_id)?;
    let events = read_trace_events(&session.trace_path(paths))?;
    if as_json {
        let mut filtered: Vec<_> = events
            .iter()
            .filter(|e| turn_filter.as_deref().is_none_or(|t| e.turn_id == t))
            .collect();
        if let Some(n) = limit {
            if filtered.len() > n {
                filtered = filtered.split_off(filtered.len() - n);
            }
        }
        for ev in filtered {
            let line = serde_json::to_string(ev)
                .map_err(|e| format!("failed to serialize trace event: {e}"))?;
            println!("{line}");
        }
    } else {
        println!(
            "{}",
            format_trace_board(&events, turn_filter.as_deref(), limit)
        );
    }
    Ok(())
}
