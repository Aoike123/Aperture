//! 环境桥接安装与内置钩子入口：
//! 提供 `aperture setup agy-bridge [--status|--uninstall]` 显式注册/卸载，
//! 以及供 Antigravity CLI `PreInvocation` 钩子回调的 `aperture internal agy-hook`。

use std::env;
use std::io::{self, Read};

use aperture_core::projection::agy_bridge;

/// 处理 `aperture setup ...` 子命令。
pub fn handle_setup(args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("agy-bridge") => handle_agy_bridge(&args[1..]),
        Some(other) => Err(format!(
            "unknown setup target `{other}` (expected `agy-bridge`)"
        )),
        None => Err("usage: aperture setup agy-bridge [--status|--uninstall]".to_string()),
    }
}

fn handle_agy_bridge(args: &[String]) -> Result<(), String> {
    let mut uninstall = false;
    let mut status_only = false;
    for flag in args {
        match flag.as_str() {
            "--uninstall" => uninstall = true,
            "--status" => status_only = true,
            other => return Err(format!("unknown flag `{other}`")),
        }
    }

    let plugin_dir = agy_bridge::bridge_plugin_dir()?;
    if status_only {
        let installed = agy_bridge::is_bridge_installed_in(&plugin_dir);
        println!(
            "agy-bridge: {} ({})",
            if installed { "installed" } else { "not_installed" },
            plugin_dir.display()
        );
        return Ok(());
    }

    if uninstall {
        let removed = agy_bridge::uninstall_bridge_plugin_at(&plugin_dir)?;
        if removed {
            println!("removed agy-bridge plugin at {}", plugin_dir.display());
        } else {
            println!(
                "agy-bridge plugin was not installed ({})",
                plugin_dir.display()
            );
        }
        return Ok(());
    }

    let exe = env::current_exe()
        .map_err(|e| format!("failed to resolve current aperture executable path: {e}"))?;
    agy_bridge::install_bridge_plugin_at(&plugin_dir, &exe)?;
    println!("installed agy-bridge plugin at {}", plugin_dir.display());
    println!("hook binary: {}", exe.display());
    println!("uninstall anytime with: aperture setup agy-bridge --uninstall");
    Ok(())
}

/// 处理 `aperture internal ...` 内部钩子子命令（跳过多余状态初始化，确保毫秒级返回）。
pub fn handle_internal(args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("agy-hook") => {
            let mut input = String::new();
            let _ = io::stdin().read_to_string(&mut input);
            let output = agy_bridge::execute_pre_invocation_hook(&input);
            println!("{output}");
            Ok(())
        }
        Some(other) => Err(format!("unknown internal subcommand `{other}`")),
        None => Err("usage: aperture internal agy-hook".to_string()),
    }
}
