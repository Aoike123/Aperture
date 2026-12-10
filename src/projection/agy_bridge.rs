//! Antigravity CLI (`agy`) 官方 `PreInvocation` 钩子桥接器：
//! 彻底取代伪造 `AGENTS.md` 目录的做法，在征得用户显式注册后通过 `agy` 官方插件 `hooks.json`
//! 在跨引擎交接的那一轮往时间线一次性注入结构化压缩检查点摘要（`systemMessage`）；
//! 脱离 Aperture 独立使用 `agy` 时无环境变量，1ms 返回 `{}`，零副作用。

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value as JsonValue, json};

use crate::infra::paths::{atomic_write_text_file, default_agy_plugins_dir, strip_verbatim_prefix};

/// 仅由 Aperture 在调用 `agy` 跨引擎交接首轮时写入子进程的环境变量名。
pub const AGY_HOOK_FILE_ENV: &str = "APERTURE_AGY_HOOK_FILE";
/// 注册到 `agy` 官方插件目录的桥接插件名。
pub const AGY_BRIDGE_PLUGIN_NAME: &str = "aperture-bridge";

/// 供 `aperture internal agy-hook` 消费的一次性检查点载荷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyHookPayload {
    pub checkpoint_summary: String,
    pub session_id: String,
    pub member: String,
    pub turns_summarized: usize,
}

/// 返回默认的 `agy` 桥接插件安装目录（`<agy_plugins_dir>/aperture-bridge`）。
pub fn bridge_plugin_dir() -> Result<PathBuf, String> {
    Ok(default_agy_plugins_dir()?.join(AGY_BRIDGE_PLUGIN_NAME))
}

/// 判断给定插件目录下是否已完整注册 `plugin.json` 与 `hooks.json`。
pub fn is_bridge_installed_in(plugin_dir: &Path) -> bool {
    plugin_dir.join("plugin.json").is_file() && plugin_dir.join("hooks.json").is_file()
}

/// 判断本机默认 `agy` 插件目录是否已安装 `aperture-bridge`。
pub fn is_bridge_installed() -> bool {
    bridge_plugin_dir()
        .map(|dir| is_bridge_installed_in(&dir))
        .unwrap_or(false)
}

/// 将 `aperture-bridge` 安装到本机默认 `agy` 插件目录。
pub fn install_bridge_plugin(aperture_bin: &Path) -> Result<PathBuf, String> {
    let dir = bridge_plugin_dir()?;
    install_bridge_plugin_at(&dir, aperture_bin)?;
    Ok(dir)
}

/// 将 `aperture-bridge`（`plugin.json` + 根目录 `hooks.json`）写入指定插件目录。
pub fn install_bridge_plugin_at(plugin_dir: &Path, aperture_bin: &Path) -> Result<(), String> {
    let plugin_manifest = json!({
        "name": AGY_BRIDGE_PLUGIN_NAME,
        "description": "Aperture one-shot PreInvocation session checkpoint bridge for Antigravity CLI"
    });
    let manifest_text = serde_json::to_string_pretty(&plugin_manifest)
        .map_err(|e| format!("failed to serialize plugin.json: {e}"))?;
    atomic_write_text_file(&plugin_dir.join("plugin.json"), &manifest_text)?;

    let command = format_hook_command(aperture_bin);
    let hooks_doc = json!({
        "aperture-session-checkpoint": {
            "enabled": true,
            "PreInvocation": [
                {
                    "type": "command",
                    "command": command,
                    "timeout": 10
                }
            ]
        }
    });
    let hooks_text = serde_json::to_string_pretty(&hooks_doc)
        .map_err(|e| format!("failed to serialize hooks.json: {e}"))?;
    atomic_write_text_file(&plugin_dir.join("hooks.json"), &hooks_text)?;
    Ok(())
}

/// 从本机默认 `agy` 插件目录卸载 `aperture-bridge`。
pub fn uninstall_bridge_plugin() -> Result<bool, String> {
    let dir = bridge_plugin_dir()?;
    uninstall_bridge_plugin_at(&dir)
}

/// 从指定插件目录卸载 `aperture-bridge`。
pub fn uninstall_bridge_plugin_at(plugin_dir: &Path) -> Result<bool, String> {
    if !plugin_dir.exists() {
        return Ok(false);
    }
    fs::remove_dir_all(plugin_dir).map_err(|e| {
        format!(
            "failed to remove agy bridge plugin dir {}: {e}",
            plugin_dir.display()
        )
    })?;
    Ok(true)
}

/// 将一次性检查点载荷原子写入 `path`，返回写入字节数。
pub fn write_hook_payload(path: &Path, payload: &AgyHookPayload) -> Result<usize, String> {
    let text = serde_json::to_string(payload)
        .map_err(|e| format!("failed to serialize agy hook payload: {e}"))?;
    let bytes = text.len();
    atomic_write_text_file(path, &text)?;
    Ok(bytes)
}

/// `aperture internal agy-hook` 的生产入口：从 `APERTURE_AGY_HOOK_FILE` 读取并消费一次性载荷。
pub fn execute_pre_invocation_hook(stdin_json: &str) -> String {
    let hook_file = std::env::var_os(AGY_HOOK_FILE_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    execute_pre_invocation_hook_with_file(stdin_json, hook_file.as_deref())
}

/// 纯确定性可测的 `PreInvocation` 钩子处理器：
/// - 无载荷文件或 `invocationNum != 0` 时直接返回 `"{}"`；
/// - `invocationNum == 0` 时读取载荷并立即删除文件（确保单轮不重复注入），异常时 fail-open 返回 `"{}"`。
pub fn execute_pre_invocation_hook_with_file(
    stdin_json: &str,
    hook_file: Option<&Path>,
) -> String {
    let Some(path) = hook_file else {
        return "{}".to_string();
    };
    let invocation_num = serde_json::from_str::<JsonValue>(stdin_json)
        .ok()
        .and_then(|v| v.get("invocationNum").and_then(JsonValue::as_u64))
        .unwrap_or(0);
    if invocation_num != 0 {
        return "{}".to_string();
    }

    let Ok(raw) = fs::read_to_string(path) else {
        return "{}".to_string();
    };
    // 一旦读取立即删除，确保同轮后续工具循环或复用绝不重复触发同一检查点。
    let _ = fs::remove_file(path);

    let Ok(payload) = serde_json::from_str::<AgyHookPayload>(&raw) else {
        return "{}".to_string();
    };
    if payload.checkpoint_summary.trim().is_empty() {
        return "{}".to_string();
    }

    json!({
        "injectSteps": [
            {
                "systemMessage": {
                    "systemMessage": payload.checkpoint_summary
                }
            }
        ]
    })
    .to_string()
}

fn format_hook_command(aperture_bin: &Path) -> String {
    let clean = strip_verbatim_prefix(aperture_bin);
    let raw = clean.to_string_lossy();
    if cfg!(windows) {
        if raw.contains(' ') {
            format!("\"\"{raw}\" internal agy-hook\"")
        } else {
            format!("{raw} internal agy-hook")
        }
    } else if raw.contains(' ') || raw.contains('\'') {
        let escaped = raw.replace('\'', "'\\''");
        format!("'{escaped}' internal agy-hook")
    } else {
        format!("{raw} internal agy-hook")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn hook_install_status_uninstall_and_one_shot_consumption() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("aperture-agy-bridge-unit-{nanos}"));
        let plugin_dir = root.join("plugins").join(AGY_BRIDGE_PLUGIN_NAME);
        let bin_path = root.join("bin with space/aperture.exe");

        assert!(!is_bridge_installed_in(&plugin_dir));
        install_bridge_plugin_at(&plugin_dir, &bin_path).unwrap();
        assert!(is_bridge_installed_in(&plugin_dir));

        let hooks_raw = fs::read_to_string(plugin_dir.join("hooks.json")).unwrap();
        assert!(hooks_raw.contains("PreInvocation"));
        assert!(hooks_raw.contains("internal agy-hook"));

        // 脱离 Aperture 无环境变量时 1ms 直接吐 `{}`。
        assert_eq!(execute_pre_invocation_hook_with_file("{}", None), "{}");

        // 存在一次性载荷，但 `invocationNum != 0` 时不注入也不消费文件。
        let payload_file = root.join("hook-turn-1.json");
        write_hook_payload(
            &payload_file,
            &AgyHookPayload {
                checkpoint_summary: "[Session Checkpoint Summary]\nTurn #1 ok".into(),
                session_id: "s1".into(),
                member: "main".into(),
                turns_summarized: 1,
            },
        )
        .unwrap();
        assert_eq!(
            execute_pre_invocation_hook_with_file(
                r#"{"invocationNum":1}"#,
                Some(&payload_file)
            ),
            "{}"
        );
        assert!(payload_file.is_file());

        // `invocationNum == 0` 注入官方 `systemMessage` 并消费删除载荷文件。
        let injected = execute_pre_invocation_hook_with_file(
            r#"{"invocationNum":0}"#,
            Some(&payload_file),
        );
        let parsed: JsonValue = serde_json::from_str(&injected).unwrap();
        assert_eq!(
            parsed["injectSteps"][0]["systemMessage"]["systemMessage"],
            "[Session Checkpoint Summary]\nTurn #1 ok"
        );
        assert!(!payload_file.exists());
        assert_eq!(
            execute_pre_invocation_hook_with_file(r#"{"invocationNum":0}"#, Some(&payload_file)),
            "{}"
        );

        assert!(uninstall_bridge_plugin_at(&plugin_dir).unwrap());
        assert!(!is_bridge_installed_in(&plugin_dir));
        assert!(!uninstall_bridge_plugin_at(&plugin_dir).unwrap());

        let _ = fs::remove_dir_all(&root);
    }
}
