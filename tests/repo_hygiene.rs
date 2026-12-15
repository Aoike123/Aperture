//! 代码健康度与 Windows 零闪烁门禁测试：
//! 1. 守住源码与测试文件同等适用的行数红线（健康 `<= 600` 行，硬上限 `<= 1000` 行）与禁用临时命名约定；
//! 2. 静态拦截 `src/infra/process.rs` 以外任何未挂 `CREATE_NO_WINDOW`（`0x0800_0000`）的裸 `Command::new(` 调用。

use std::fs;
use std::path::{Path, PathBuf};

const MAX_HARD_LINES: usize = 1000;
const HEALTHY_TARGET_LINES: usize = 600;
const FORBIDDEN_SUFFIXES: &[&str] = &["_round2", "_step_c", "_part2", "_misc", "_helpers"];

fn collect_files_by_ext(dir: &Path, allowed_exts: &[&str], out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_files_by_ext(&path, allowed_exts, out);
        } else if path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|ext| allowed_exts.iter().any(|a| ext.eq_ignore_ascii_case(a)))
        {
            out.push(path);
        }
    }
}

/// 拆分源码中的「宿主代码片段」与「`r#...#` 原始字符串内嵌夹具片段」，
/// 确保宿主代码统一走 `headless_command`，且内嵌独立夹具若调用子进程也显式声明 `creation_flags(0x0800_0000)`。
fn split_host_and_raw_strings(src: &str) -> (String, Vec<String>) {
    let bytes = src.as_bytes();
    let mut host = String::with_capacity(src.len());
    let mut raws = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'r' {
            let mut hashes = 0usize;
            while i + 1 + hashes < bytes.len() && bytes[i + 1 + hashes] == b'#' {
                hashes += 1;
            }
            if hashes > 0 && i + 1 + hashes < bytes.len() && bytes[i + 1 + hashes] == b'"' {
                let content_start = i + 2 + hashes;
                let mut cursor = content_start;
                let mut end_pos = None;
                while cursor < bytes.len() {
                    if bytes[cursor] == b'"'
                        && cursor + hashes < bytes.len()
                        && bytes[cursor + 1..=cursor + hashes].iter().all(|&b| b == b'#')
                    {
                        end_pos = Some(cursor);
                        break;
                    }
                    cursor += 1;
                }
                if let Some(close_quote) = end_pos {
                    raws.push(src[content_start..close_quote].to_string());
                    host.push_str("\"<raw>\"");
                    i = close_quote + 1 + hashes;
                    continue;
                }
            }
        }
        let ch = src[i..].chars().next().unwrap();
        host.push(ch);
        i += ch.len_utf8();
    }
    (host, raws)
}

fn check_no_window_command_hygiene(rel_slash: &str, content: &str) -> Option<String> {
    if rel_slash == "src/infra/process.rs" {
        return None;
    }
    let raw_cmd = concat!("Command", "::new(");
    let alias_cmd = concat!("StdCommand", "::new(");
    let (host, raw_literals) = split_host_and_raw_strings(content);

    // 剔除行注释后再检查宿主代码，避免文档注释误报。
    let host_code: String = host
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    let proc_import = concat!("process", "::Command");
    if host_code.contains(raw_cmd) || host_code.contains(alias_cmd) {
        return Some(format!(
            "{rel_slash}: direct `{raw_cmd}` is forbidden; use `headless_command` (`CREATE_NO_WINDOW`)"
        ));
    }

    for snippet in raw_literals {
        if snippet.contains(raw_cmd)
            || snippet.contains(alias_cmd)
            || snippet.contains(proc_import)
        {
            let has_no_win_flag = snippet.contains("creation_flags")
                && (snippet.contains("0x0800_0000")
                    || snippet.contains("0x08000000")
                    || snippet.contains("CREATE_NO_WINDOW"));
            if !has_no_win_flag {
                return Some(format!(
                    "{rel_slash}: embedded fixture spawns Command without `creation_flags(0x0800_0000)`"
                ));
            }
        }
    }
    None
}

#[test]
fn rust_sources_and_tests_respect_health_gate() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    collect_files_by_ext(&manifest_dir.join("src"), &["rs"], &mut files);
    collect_files_by_ext(&manifest_dir.join("tests"), &["rs"], &mut files);
    let desktop_src = manifest_dir.join("desktop").join("src");
    if desktop_src.is_dir() {
        collect_files_by_ext(&desktop_src, &["rs"], &mut files);
    }
    let ui_dir = manifest_dir.join("ui");
    if ui_dir.is_dir() {
        collect_files_by_ext(&ui_dir, &["html", "css", "js"], &mut files);
    }
    files.sort();

    assert!(
        !files.is_empty(),
        "expected Rust source/test files under src/ and tests/"
    );

    let mut oversized_warnings = Vec::new();
    let mut flicker_violations = Vec::new();
    for path in files {
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        for forbidden in FORBIDDEN_SUFFIXES {
            assert!(
                !stem.contains(forbidden),
                "forbidden filename pattern `{forbidden}` detected in {}",
                path.display()
            );
        }

        let content = fs::read_to_string(&path).expect("rust file should be UTF-8");
        let lines = content.lines().count();
        assert!(
            lines <= MAX_HARD_LINES,
            "{} has {lines} lines, exceeding hard limit {MAX_HARD_LINES}",
            path.display()
        );
        if lines > HEALTHY_TARGET_LINES {
            oversized_warnings.push(format!("{}: {lines} lines", path.display()));
        }

        let is_rust = path.extension().and_then(|s| s.to_str()) == Some("rs");
        let rel_slash = path
            .strip_prefix(&manifest_dir)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        if is_rust
            && let Some(violation) = check_no_window_command_hygiene(&rel_slash, &content)
        {
            flicker_violations.push(violation);
        }
    }

    assert!(
        oversized_warnings.is_empty(),
        "files above healthy 600-line target should be split:\n{}",
        oversized_warnings.join("\n")
    );
    assert!(
        flicker_violations.is_empty(),
        "Windows zero-flicker (`CREATE_NO_WINDOW`) violations detected:\n{}",
        flicker_violations.join("\n")
    );
}
