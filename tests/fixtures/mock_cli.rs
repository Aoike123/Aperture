//! 纯标准库的多 CLI 原生模拟二进制源码，供 M1 集成测试编译执行；
//! 覆盖 `pi` / `codex` / `agy` / `claude` 四家协议，捕获投影生成的 JSONL 会话、
//! `PreInvocation` 钩子载荷、号池隔离环境及 100% 纯净用户输入契约。

use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn find_flag_val(args: &[String], flag: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone())
}

fn collect_flag_vals(args: &[String], flag: &str) -> Vec<String> {
    args.windows(2)
        .filter(|w| w[0] == flag)
        .map(|w| w[1].clone())
        .collect()
}

fn find_file_with_suffix(root: &Path, suffix: &str) -> Option<PathBuf> {
    if !root.is_dir() {
        return None;
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if p
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.ends_with(suffix))
            {
                return Some(p);
            }
        }
    }
    None
}

fn extract_json_str_field(json_line: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":\"");
    let start = json_line.find(&needle)? + needle.len();
    let rest = &json_line[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn opt_json_str(val: Option<&str>) -> String {
    match val {
        Some(s) => format!("\"{}\"", esc(s)),
        None => "null".to_string(),
    }
}

fn extract_system_context_json_literal(mode: &str, args: &[String]) -> String {
    match mode {
        "pi" | "claude" => {
            if let Some(val) = find_flag_val(args, "--append-system-prompt") {
                if mode == "pi" {
                    if let Ok(content) = fs::read_to_string(&val) {
                        return format!("\"{}\"", esc(&content));
                    }
                }
                return format!("\"{}\"", esc(&val));
            }
            "null".to_string()
        }
        "codex" => {
            for w in args.windows(2) {
                if w[0] == "-c" {
                    if let Some(lit) = w[1].strip_prefix("developer_instructions=") {
                        return lit.to_string();
                    }
                }
            }
            "null".to_string()
        }
        _ => "null".to_string(),
    }
}

fn main() {
    let mode = env::var("MOCK_MODE").unwrap_or_else(|_| "pi".to_string());
    let fail_modes = env::var("MOCK_FAIL_MODES").unwrap_or_default();
    let force_fail = env::var("MOCK_FORCE_FAIL").unwrap_or_default();
    let args: Vec<String> = env::args().skip(1).collect();
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));

    let prompt = if mode == "agy" {
        args.iter()
            .find_map(|a| a.strip_prefix("-p=").map(str::to_string))
            .unwrap_or_default()
    } else {
        let mut buf = String::new();
        let _ = io::stdin().read_to_string(&mut buf);
        buf
    };

    let pi_session_file = find_flag_val(&args, "--session");
    let pi_session_content = pi_session_file
        .as_deref()
        .and_then(|p| fs::read_to_string(p).ok());

    let codex_home = env::var("CODEX_HOME").ok();
    let codex_resume_id = find_flag_val(&args, "resume");
    let codex_rollout_content = codex_home.as_deref().and_then(|home| {
        let id = codex_resume_id.as_deref()?;
        let found = find_file_with_suffix(&Path::new(home).join("sessions"), &format!("{id}.jsonl"))?;
        fs::read_to_string(found).ok()
    });

    let claude_config_dir = env::var("CLAUDE_CONFIG_DIR").ok();
    let claude_resume_id = find_flag_val(&args, "--resume");
    let claude_session_content = claude_config_dir.as_deref().and_then(|dir| {
        let id = claude_resume_id.as_deref()?;
        let found = find_file_with_suffix(&Path::new(dir).join("projects"), &format!("{id}.jsonl"))?;
        fs::read_to_string(found).ok()
    });

    let agy_hook_payload = env::var("APERTURE_AGY_HOOK_FILE")
        .ok()
        .and_then(|p| fs::read_to_string(p).ok());

    if let Ok(cap_path) = env::var("MOCK_CAPTURE_FILE") {
        let sys_ctx_json = extract_system_context_json_literal(&mode, &args);
        let skills_json = collect_flag_vals(&args, "--skill")
            .iter()
            .map(|s| format!("\"{}\"", esc(s)))
            .collect::<Vec<_>>()
            .join(",");
        let has_board_env = env::var_os("APERTURE_BOARD_PATH").is_some();
        let args_json = args
            .iter()
            .map(|a| format!("\"{}\"", esc(a)))
            .collect::<Vec<_>>()
            .join(",");
        let line = format!(
            "{{\"mode\":\"{}\",\"cwd\":\"{}\",\"prompt\":\"{}\",\"system_context\":{},\"skills\":[{}],\"codex_home\":{},\"claude_config_dir\":{},\"pi_session_content\":{},\"codex_rollout_content\":{},\"claude_session_content\":{},\"agy_hook_payload\":{},\"has_board_env\":{},\"args\":[{}]}}",
            esc(&mode),
            esc(&cwd.to_string_lossy()),
            esc(&prompt),
            sys_ctx_json,
            skills_json,
            opt_json_str(codex_home.as_deref()),
            opt_json_str(claude_config_dir.as_deref()),
            opt_json_str(pi_session_content.as_deref()),
            opt_json_str(codex_rollout_content.as_deref()),
            opt_json_str(claude_session_content.as_deref()),
            opt_json_str(agy_hook_payload.as_deref()),
            has_board_env,
            args_json
        );
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(cap_path) {
            let _ = writeln!(f, "{line}");
        }
    }

    let fails: Vec<&str> = fail_modes.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
    match mode.as_str() {
        "pi" => {
            let pi_id = pi_session_content
                .as_deref()
                .and_then(|raw| raw.lines().next())
                .and_then(|l| extract_json_str_field(l, "id"))
                .or_else(|| find_flag_val(&args, "--session-id"))
                .unwrap_or_else(|| "pi-thread-901".to_string());
            if env::var("MOCK_PI_WRITE_SESSION").as_deref() == Ok("1") && pi_session_file.is_none() {
                if let Ok(sdir) = env::var("PI_CODING_AGENT_SESSION_DIR") {
                    let _ = fs::create_dir_all(&sdir);
                    let fpath = Path::new(&sdir).join(format!("2026-12-10T00-00-00Z_{pi_id}.jsonl"));
                    let content = format!(
                        "{{\"type\":\"session\",\"version\":3,\"id\":\"{pi_id}\",\"timestamp\":\"2026-12-10T00:00:00.000Z\",\"cwd\":\"{}\"}}\n\
                         {{\"type\":\"message\",\"id\":\"1111aaaa\",\"parentId\":null,\"timestamp\":\"2026-12-10T00:00:01.000Z\",\"message\":{{\"role\":\"user\",\"content\":\"{}\",\"timestamp\":1796900001000}}}}\n\
                         {{\"type\":\"message\",\"id\":\"2222bbbb\",\"parentId\":\"1111aaaa\",\"timestamp\":\"2026-12-10T00:00:02.000Z\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"Pi完成初版改动\"}}],\"api\":\"mock\",\"provider\":\"mock\",\"model\":\"mock\",\"usage\":{{}},\"stopReason\":\"stop\",\"timestamp\":1796900002000}}}}\n",
                        esc(&cwd.to_string_lossy()),
                        esc(&prompt)
                    );
                    let _ = fs::write(fpath, content);
                }
            }
            println!("{{\"type\":\"session\",\"version\":3,\"id\":\"{pi_id}\",\"timestamp\":\"2026-12-10T00:00:00Z\",\"cwd\":\".\"}}");
            if fails.contains(&"pi:abort") || force_fail == "abort" {
                println!(r#"{{"type":"agent_settled","aborted":true}}"#);
                return;
            }
            if fails.contains(&"pi") || force_fail == "1" {
                println!(r#"{{"type":"message_end","message":{{"role":"assistant","content":[],"stopReason":"error","errorMessage":"mock pi quota exceeded"}}}}"#);
                println!(r#"{{"type":"agent_settled","aborted":false}}"#);
                return;
            }
            let _ = fs::write(cwd.join("README.md"), "# Modified by mock pi\n");
            println!(r#"{{"type":"message_update","assistantMessageEvent":{{"type":"thinking_delta","contentIndex":0,"delta":"pi分析工作区"}}}}"#);
            println!(r#"{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"Pi完成初版改动"}}],"stopReason":"stop"}}}}"#);
            println!(r#"{{"type":"agent_settled","aborted":false}}"#);
        }
        "codex" => {
            if fails.contains(&"codex") || force_fail == "1" {
                println!(r#"{{"type":"turn.failed","error":{{"message":"mock codex quota hit"}}}}"#);
                std::process::exit(1);
            }
            let thread_id = codex_resume_id.unwrap_or_else(|| {
                let acct_tag = codex_home
                    .as_deref()
                    .and_then(|h| Path::new(h).file_name().map(|s| s.to_string_lossy().into_owned()))
                    .unwrap_or_else(|| "202".to_string());
                format!("codex-thr-{acct_tag}")
            });
            println!("{{\"type\":\"thread.started\",\"thread_id\":\"{thread_id}\"}}");
            println!(r#"{{"type":"item.completed","item":{{"id":"warn-0","type":"error","message":"Under-development features enabled: multi_agent. Under-development features are incomplete and may behave unpredictably."}}}}"#);
            println!(r#"{{"type":"error","message":"Reconnecting... 1/3"}}"#);
            println!(r#"{{"type":"item.started","item":{{"id":"cmd-1","type":"command_execution","command":"cargo check"}}}}"#);
            println!(r#"{{"type":"item.completed","item":{{"id":"cmd-1","type":"command_execution","command":"cargo check","aggregated_output":"ok","exit_code":0}}}}"#);
            println!(r#"{{"type":"item.updated","item":{{"id":"msg-1","type":"agent_message","text":"Codex已"}}}}"#);
            println!(r#"{{"type":"item.completed","item":{{"id":"msg-1","type":"agent_message","phase":"final_answer","text":"Codex已复核修改"}}}}"#);
            println!(r#"{{"type":"turn.completed"}}"#);
        }
        "claude" => {
            if fails.contains(&"claude") || force_fail == "1" {
                println!(r#"{{"type":"result","subtype":"error_during_execution","is_error":true,"errors":["mock claude quota hit"]}}"#);
                std::process::exit(1);
            }
            let session_id = claude_resume_id.unwrap_or_else(|| {
                let acct_tag = claude_config_dir
                    .as_deref()
                    .and_then(|h| Path::new(h).file_name().map(|s| s.to_string_lossy().into_owned()))
                    .unwrap_or_else(|| "404".to_string());
                format!("claude-sess-{acct_tag}")
            });
            println!("{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"{session_id}\",\"cwd\":\".\"}}");
            println!("{{\"type\":\"assistant\",\"session_id\":\"{session_id}\",\"message\":{{\"id\":\"m1\",\"role\":\"assistant\",\"content\":[{{\"type\":\"thinking\",\"thinking\":\"Claude检查项目\"}},{{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"Bash\",\"input\":{{\"command\":\"cargo test\"}}}}]}}}}");
            println!("{{\"type\":\"user\",\"session_id\":\"{session_id}\",\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"tool_result\",\"tool_use_id\":\"toolu_1\",\"content\":\"ok\",\"is_error\":false}}]}}}}");
            println!("{{\"type\":\"assistant\",\"session_id\":\"{session_id}\",\"message\":{{\"id\":\"m2\",\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"Claude已接棒完成\"}}]}}}}");
            println!("{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"{session_id}\",\"result\":\"Claude已接棒完成\"}}");
        }
        "agy" => {
            if fails.contains(&"agy") || force_fail == "1" || prompt.contains("trigger-agy-error") {
                println!(r#"{{"event":"result","result":{{"conversation_id":"","status":"ERROR","response":"","error":"agy model rejected"}}}}"#);
                std::process::exit(1);
            }
            println!(r#"{{"event":"init","conversation_id":"agy-conv-303","init":{{"cwd":"."}}}}"#);
            println!(r#"{{"event":"step_update","step_update":{{"conversation_id":"agy-conv-303","step_index":0,"state":"DONE","step_type":"user_input"}}}}"#);
            if agy_hook_payload.is_some() {
                println!(r#"{{"event":"step_update","step_update":{{"conversation_id":"agy-conv-303","step_index":1,"state":"DONE","step_type":"system_message","duration_seconds":0}}}}"#);
            }
            println!(r#"{{"event":"step_update","step_update":{{"conversation_id":"agy-conv-303","step_index":2,"state":"ACTIVE","step_type":"view_file","path":"README.md"}}}}"#);
            println!(r#"{{"event":"step_update","step_update":{{"conversation_id":"agy-conv-303","step_index":2,"state":"DONE","step_type":"view_file","duration_seconds":0.25}}}}"#);
            println!(r#"{{"event":"step_update","step_update":{{"conversation_id":"agy-conv-303","step_index":3,"state":"ACTIVE","step_type":"agent_response","text_delta":"Agy收尾"}}}}"#);
            println!(r#"{{"event":"step_update","step_update":{{"conversation_id":"agy-conv-303","step_index":3,"state":"DONE","step_type":"agent_response","text_delta":"完成","duration_seconds":0.5}}}}"#);
            println!(r#"{{"event":"result","result":{{"conversation_id":"agy-conv-303","status":"SUCCESS","response":"Agy收尾完成"}}}}"#);
        }
        other => {
            eprintln!("unknown mock mode: {other}");
            std::process::exit(2);
        }
    }
}
