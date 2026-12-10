//! 代码健康度门禁测试：
//! 守住源码与测试文件同等适用的行数红线（`<= 1000` 行）与禁用临时命名约定。

use std::fs;
use std::path::{Path, PathBuf};

const MAX_HARD_LINES: usize = 1000;
const HEALTHY_TARGET_LINES: usize = 600;
const FORBIDDEN_SUFFIXES: &[&str] = &["_round2", "_step_c", "_part2", "_misc", "_helpers"];

fn collect_rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rust_files(&path, out);
        } else if path.extension().and_then(|s| s.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

#[test]
fn rust_sources_and_tests_respect_health_gate() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    collect_rust_files(&manifest_dir.join("src"), &mut files);
    collect_rust_files(&manifest_dir.join("tests"), &mut files);
    files.sort();

    assert!(
        !files.is_empty(),
        "expected Rust source/test files under src/ and tests/"
    );

    let mut oversized_warnings = Vec::new();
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
    }

    assert!(
        oversized_warnings.is_empty(),
        "files above healthy 600-line target should be split:\n{}",
        oversized_warnings.join("\n")
    );
}
