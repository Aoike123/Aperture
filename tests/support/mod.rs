//! 集成测试共享无窗子进程与编译缓存工具（`CREATE_NO_WINDOW`）：
//! 统一封装 `aperture_core::infra::process::headless_command` 与基于内容哈希的测试夹具二进制缓存，
//! 彻底消除 Windows 下拉起 `git` / `rustc` / `cmd` / 模拟 CLI 时的控制台闪窗。

#![allow(dead_code)]

use std::ffi::OsStr;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use aperture_core::infra::process::headless_command;

static STAGE_SEQ: AtomicU64 = AtomicU64::new(1);
static SHARED_MOCK_CLI: OnceLock<PathBuf> = OnceLock::new();

const SHARED_MOCK_CLI_SRC: &str = include_str!("../fixtures/mock_cli.rs");

/// 构造在 Windows 下自动附带 `CREATE_NO_WINDOW`（`0x0800_0000`）的无窗子进程命令。
pub fn headless_cmd<S: AsRef<OsStr>>(program: S) -> Command {
    headless_command(program)
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// 按 `{stem}:{source}` 的 64 位 FNV-1a 内容哈希编译并缓存独立 Rust 测试夹具可执行文件。
pub fn compile_cached_fixture(stem: &str, source: &str) -> PathBuf {
    let cache_dir = std::env::temp_dir().join("aperture-test-bin-cache");
    fs::create_dir_all(&cache_dir).expect("create aperture-test-bin-cache");
    let hash = fnv1a64(format!("{stem}:{source}").as_bytes());
    let bin = cache_dir.join(format!(
        "{stem}_{hash:016x}{}",
        std::env::consts::EXE_SUFFIX
    ));

    if !bin.is_file() {
        let pid = std::process::id();
        let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let stage_dir = cache_dir.join(format!("stage_{stem}_{pid}_{seq}"));
        fs::create_dir_all(&stage_dir).expect("create fixture stage dir");
        let src = stage_dir.join(format!("{stem}.rs"));
        let tmp_bin = stage_dir.join(format!("{stem}{}", std::env::consts::EXE_SUFFIX));
        fs::write(&src, source).expect("write fixture source");

        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let output = headless_cmd(rustc)
            .arg(&src)
            .arg("-O")
            .arg("-o")
            .arg(&tmp_bin)
            .output()
            .expect("rustc should compile cached test fixture");
        assert!(
            output.status.success(),
            "failed to compile fixture {stem}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        if !bin.is_file() {
            let _ = fs::rename(&tmp_bin, &bin);
        }
        let _ = fs::remove_dir_all(&stage_dir);
    }

    assert!(
        bin.is_file(),
        "cached fixture binary missing after compile: {}",
        bin.display()
    );
    bin
}

/// 返回全局共享缓存并预热完成的 `fixtures/mock_cli.rs` 可执行文件路径。
pub fn shared_mock_cli_binary() -> PathBuf {
    SHARED_MOCK_CLI
        .get_or_init(|| {
            let bin = compile_cached_fixture("shared_mock_cli", SHARED_MOCK_CLI_SRC);
            let _ = headless_cmd(&bin)
                .env("MOCK_MODE", "codex")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            bin
        })
        .clone()
}
