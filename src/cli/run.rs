//! `aperture run` 子命令：支持单槽位原生执行、多 CLI / 多号池轮换、原生上下文投影与轨迹录制。

use std::io::{self, Write};
use std::path::PathBuf;
use std::time::Duration;

use aperture_core::engine::event::{AgentEvent, RunOptions, TurnStatus};
use aperture_core::engine::rotate::{RotationOptions, run_member_turn_with_hook};
use aperture_core::engine::switcher::{EngineSlot, RouteRequest, StaticSwitcher};
use aperture_core::infra::paths::AperturePaths;
use aperture_core::infra::process::{clear_ctrlc_cancel, install_ctrlc_cancel};
use aperture_core::session::{Session, WorkspaceMode};
use aperture_core::workspace::SharedWorkspace;
use aperture_core::workspace::worktree::AllocateOptions;

use crate::cli::{next_val, resolve_repo_or_cwd};

pub fn handle_run(paths: &AperturePaths, args: &[String]) -> Result<(), String> {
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

    let switcher = StaticSwitcher::load_or_default(paths)?;
    let preferred_engine = parsed.slot.as_ref().map(|s| s.engine);
    let preferred_profile = parsed
        .profile_override
        .clone()
        .or_else(|| parsed.slot.as_ref().map(|s| s.profile.clone()));
    let route_req = RouteRequest {
        preferred_engine,
        preferred_profile,
        model_override: parsed.model.clone(),
        member_name: parsed.member_name.clone(),
    };
    let resolved_skills: Vec<PathBuf> = parsed
        .skill_paths
        .iter()
        .map(|p| {
            p.to_str()
                .and_then(|s| aperture_core::collab::resolve_skill_path(paths, s).ok())
                .unwrap_or_else(|| p.clone())
        })
        .collect();
    let run_opts = RunOptions {
        prompt: parsed.prompt,
        skill_paths: resolved_skills,
        model_override: parsed.model,
        thinking_level: parsed.thinking,
        timeout: parsed.timeout_secs.map(Duration::from_secs),
        ..Default::default()
    };
    let rotation_opts = RotationOptions {
        fallback_slots: parsed.fallbacks,
        auto_rotate: parsed.auto_rotate,
        auto_context: parsed.auto_context,
        trace_enabled: if parsed.no_trace { Some(false) } else { None },
        agy_bridge_override: None,
    };

    let mut ui = StreamPrinter::default();
    let res = run_member_turn_with_hook(
        paths,
        &ws,
        &mut session,
        &parsed.member_name,
        &switcher,
        &route_req,
        &run_opts,
        &rotation_opts,
        install_ctrlc_cancel,
        &mut |ev| ui.on_event(ev),
    );
    clear_ctrlc_cancel();
    ui.finish();

    let rot = res?;
    let mut extra_tags = String::new();
    if rot.attempts.len() > 1 {
        let trace: Vec<String> = rot
            .attempts
            .iter()
            .map(|a| {
                let st = a.status.map(|s| s.as_str()).unwrap_or("launch_err");
                format!("{}({st})", a.slot.key())
            })
            .collect();
        extra_tags.push_str(&format!(" attempts={}", trace.join("->")));
    }
    if rot.carried_turns > 0 {
        extra_tags.push_str(&format!(
            " context_turns={} via={}",
            rot.carried_turns,
            rot.projection_channel.short_label()
        ));
    }

    eprintln!(
        "\n[aperture] status={} session={} member={} slot={}:{}{} work_dir={} native_id={} trace={}",
        rot.result.status.as_str(),
        session.session_id,
        parsed.member_name,
        rot.selected.target.engine.as_str(),
        rot.selected.target.profile_name,
        extra_tags,
        rot.selected.work_dir.display(),
        rot.result.native_session_id.as_deref().unwrap_or("-"),
        if rot.trace_path.is_some() { "on" } else { "off" }
    );

    if rot.result.status == TurnStatus::Completed {
        Ok(())
    } else {
        Err(rot
            .result
            .error_message
            .unwrap_or_else(|| format!("turn ended with status `{}`", rot.result.status.as_str())))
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

#[derive(Debug, PartialEq, Eq)]
struct RunArgs {
    repo: Option<PathBuf>,
    session_id: Option<String>,
    member_name: String,
    mode: WorkspaceMode,
    slot: Option<EngineSlot>,
    auto_rotate: bool,
    profile_override: Option<String>,
    fallbacks: Vec<EngineSlot>,
    skill_paths: Vec<PathBuf>,
    auto_context: bool,
    no_trace: bool,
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
        slot: None,
        auto_rotate: false,
        profile_override: None,
        fallbacks: Vec::new(),
        skill_paths: Vec::new(),
        auto_context: true,
        no_trace: false,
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
            "--engine" => {
                let raw = next_val(args, &mut i, "--engine")?;
                if raw.trim().eq_ignore_ascii_case("auto") {
                    out.slot = None;
                    out.auto_rotate = true;
                } else {
                    out.slot = Some(EngineSlot::parse(raw)?);
                    out.auto_rotate = false;
                }
            }
            "--profile" => {
                out.profile_override = Some(next_val(args, &mut i, "--profile")?.to_string());
            }
            "--fallback" => {
                let raw = next_val(args, &mut i, "--fallback")?;
                for token in raw.split(',') {
                    let trimmed = token.trim();
                    if !trimmed.is_empty() {
                        out.fallbacks.push(EngineSlot::parse(trimmed)?);
                    }
                }
            }
            "--skill" => out
                .skill_paths
                .push(PathBuf::from(next_val(args, &mut i, "--skill")?)),
            "--no-context" | "--no-handoff" => out.auto_context = false,
            "--no-trace" => out.no_trace = true,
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

#[cfg(test)]
mod tests {
    use super::*;
    use aperture_core::engine::switcher::EngineKind;

    #[test]
    fn parses_slot_pool_fallbacks_skills_and_trace_flags() {
        let raw: Vec<String> = [
            "--engine",
            "codex:acct-1",
            "--fallback",
            "codex:acct-2,pi:deepseek",
            "--skill",
            "/skills/rust",
            "--no-context",
            "--no-trace",
            "--",
            "检查项目",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let parsed = parse_run_args(&raw).unwrap();
        assert_eq!(
            parsed.slot,
            Some(EngineSlot::new(EngineKind::Codex, "acct-1"))
        );
        assert!(!parsed.auto_rotate);
        assert_eq!(
            parsed.fallbacks,
            vec![
                EngineSlot::new(EngineKind::Codex, "acct-2"),
                EngineSlot::new(EngineKind::Pi, "deepseek"),
            ]
        );
        assert_eq!(parsed.skill_paths, vec![PathBuf::from("/skills/rust")]);
        assert!(!parsed.auto_context);
        assert!(parsed.no_trace);
        assert_eq!(parsed.prompt, "检查项目");

        let auto_raw: Vec<String> = ["--engine", "auto", "继续工作"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let auto_parsed = parse_run_args(&auto_raw).unwrap();
        assert_eq!(auto_parsed.slot, None);
        assert!(auto_parsed.auto_rotate);
    }
}
