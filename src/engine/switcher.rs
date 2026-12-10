//! EngineSwitcher（切换者）：位于会话成员与底层 CLI 适配器之间的路由与隔离层。

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::infra::paths::{AperturePaths, strip_verbatim_prefix};

/// 首期支持的三家 CLI 引擎（Claude / DSH 留待后续扩展）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineKind {
    Pi,
    Codex,
    Agy,
}

impl EngineKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pi => "pi",
            Self::Codex => "codex",
            Self::Agy => "agy",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pi" => Ok(Self::Pi),
            "codex" => Ok(Self::Codex),
            "agy" => Ok(Self::Agy),
            other => Err(format!(
                "unknown engine `{other}` (expected `pi`, `codex`, or `agy`)"
            )),
        }
    }

    /// 返回当前操作系统下该引擎默认的可执行文件名。
    pub fn default_binary(self) -> PathBuf {
        match self {
            Self::Pi => {
                if cfg!(windows) {
                    // Windows 下 `pi` 为 `.cmd` 封装脚本，M0b 已通过 Job Object 托管整棵进程树。
                    PathBuf::from("pi.cmd")
                } else {
                    PathBuf::from("pi")
                }
            }
            Self::Codex => PathBuf::from("codex"),
            Self::Agy => PathBuf::from("agy"),
        }
    }
}

/// 单个命名引擎档案（默认档案名为 `default`，多账号池时可命名为 `deepseek`、`pool-1` 等）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineProfile {
    pub name: String,
    pub engine: EngineKind,
    pub binary: Option<PathBuf>,
    pub model: Option<String>,
    /// 为 `false` 时复用本机默认账号凭据（不生成多余的 `accounts/` 目录）；
    /// 为 `true` 时覆盖 `PI_CODING_AGENT_DIR` / `CODEX_HOME` 做彻底号池隔离。
    #[serde(default)]
    pub isolated_home: bool,
    #[serde(default)]
    pub extra_env: BTreeMap<String, String>,
}

/// 会话/运行时向 [`EngineSwitcher::select`] 发起的选路请求。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteRequest {
    pub preferred_engine: Option<EngineKind>,
    pub preferred_profile: Option<String>,
    pub model_override: Option<String>,
    pub member_name: String,
}

/// 切换者为单轮调用解析出的目标引擎与独立隔离环境。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineTarget {
    pub profile_name: String,
    pub engine: EngineKind,
    pub binary_hint: PathBuf,
    pub model: Option<String>,
    pub isolated_env: BTreeMap<String, String>,
}

/// 引擎选择、多 CLI 轮换与未来配额降级调度的统一扩展接口。
pub trait EngineSwitcher {
    fn select(&self, paths: &AperturePaths, req: &RouteRequest) -> Result<EngineTarget, String>;
    fn profiles(&self) -> &[EngineProfile];
}

/// 地基阶段的最小静态切换者：在接入配额账本前，按显式指定或默认顺序选择引擎。
#[derive(Debug, Clone)]
pub struct StaticSwitcher {
    profiles: Vec<EngineProfile>,
}

impl StaticSwitcher {
    pub fn new(profiles: Vec<EngineProfile>) -> Self {
        Self { profiles }
    }

    /// 注册首期三家引擎的 `default` 档案，默认复用本机凭据并优先选 `pi`。
    pub fn default_tier1() -> Self {
        Self::new(vec![
            EngineProfile {
                name: "default".to_string(),
                engine: EngineKind::Pi,
                binary: None,
                model: None,
                isolated_home: false,
                extra_env: BTreeMap::new(),
            },
            EngineProfile {
                name: "default".to_string(),
                engine: EngineKind::Codex,
                binary: None,
                model: None,
                isolated_home: false,
                extra_env: BTreeMap::new(),
            },
            EngineProfile {
                name: "default".to_string(),
                engine: EngineKind::Agy,
                binary: None,
                model: None,
                isolated_home: false,
                extra_env: BTreeMap::new(),
            },
        ])
    }

    fn resolve_profile(&self, req: &RouteRequest) -> Result<&EngineProfile, String> {
        match (req.preferred_engine, req.preferred_profile.as_deref()) {
            (Some(engine), Some(profile_name)) => self
                .profiles
                .iter()
                .find(|p| p.engine == engine && p.name == profile_name)
                .ok_or_else(|| {
                    format!(
                        "profile `{profile_name}` is not registered for engine `{}`",
                        engine.as_str()
                    )
                }),
            (None, Some(profile_name)) => self
                .profiles
                .iter()
                .find(|p| p.name == profile_name)
                .ok_or_else(|| format!("engine profile `{profile_name}` is not registered")),
            (Some(engine), None) => self
                .profiles
                .iter()
                .find(|p| p.engine == engine)
                .ok_or_else(|| format!("no profile registered for engine `{}`", engine.as_str())),
            (None, None) => self
                .profiles
                .first()
                .ok_or_else(|| "no engine profiles configured".to_string()),
        }
    }
}

impl EngineSwitcher for StaticSwitcher {
    fn select(&self, paths: &AperturePaths, req: &RouteRequest) -> Result<EngineTarget, String> {
        let profile = self.resolve_profile(req)?;
        let binary_hint = profile
            .binary
            .clone()
            .unwrap_or_else(|| profile.engine.default_binary());
        let model = req.model_override.clone().or_else(|| profile.model.clone());
        let isolated_env = build_isolated_env(paths, profile);

        Ok(EngineTarget {
            profile_name: profile.name.clone(),
            engine: profile.engine,
            binary_hint,
            model,
            isolated_env,
        })
    }

    fn profiles(&self) -> &[EngineProfile] {
        &self.profiles
    }
}

/// 仅当开启 `isolated_home` 时才拼装独立账号目录 `accounts/<引擎>/<档案>/`；
/// 平时复用本机登录态，原生会话文件由 `launch.rs` 统一归档到对应 `sessions/<id>/native/` 下。
fn build_isolated_env(paths: &AperturePaths, profile: &EngineProfile) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    if profile.isolated_home {
        let home = strip_verbatim_prefix(&paths.engine_home_dir(profile.engine.as_str(), &profile.name));
        let home_str = home.to_string_lossy().into_owned();
        match profile.engine {
            EngineKind::Pi => {
                env.insert("PI_CODING_AGENT_DIR".to_string(), home_str);
            }
            EngineKind::Codex => {
                env.insert("CODEX_HOME".to_string(), home_str);
            }
            EngineKind::Agy => {
                env.insert("APERTURE_AGY_PROFILE_DIR".to_string(), home_str);
            }
        }
    }

    for (k, v) in &profile.extra_env {
        env.insert(k.clone(), v.clone());
    }
    env
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_switcher_defaults_keep_host_auth_without_pi_nesting() {
        let paths = AperturePaths::from_root(r"C:\Temp\aperture-test");
        let switcher = StaticSwitcher::default_tier1();

        let pi = switcher
            .select(
                &paths,
                &RouteRequest {
                    preferred_engine: Some(EngineKind::Pi),
                    preferred_profile: Some("default".to_string()),
                    model_override: Some("deepseek/deepseek-chat".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(pi.engine, EngineKind::Pi);
        assert_eq!(pi.profile_name, "default");
        assert_eq!(pi.model.as_deref(), Some("deepseek/deepseek-chat"));
        assert!(pi.isolated_env.is_empty());

        let codex = switcher
            .select(
                &paths,
                &RouteRequest {
                    preferred_engine: Some(EngineKind::Codex),
                    preferred_profile: Some("default".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(codex.engine, EngineKind::Codex);
        assert_eq!(codex.profile_name, "default");
        assert!(codex.isolated_env.is_empty());

        let agy = switcher
            .select(
                &paths,
                &RouteRequest {
                    preferred_engine: Some(EngineKind::Agy),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(agy.engine, EngineKind::Agy);
        assert_eq!(agy.profile_name, "default");
    }

    #[test]
    fn isolated_home_profile_uses_clean_account_paths() {
        let paths = AperturePaths::from_root(r"C:\Temp\aperture-test");
        let switcher = StaticSwitcher::new(vec![
            EngineProfile {
                name: "default".to_string(),
                engine: EngineKind::Pi,
                binary: None,
                model: None,
                isolated_home: true,
                extra_env: BTreeMap::new(),
            },
            EngineProfile {
                name: "default".to_string(),
                engine: EngineKind::Codex,
                binary: None,
                model: None,
                isolated_home: true,
                extra_env: BTreeMap::new(),
            },
        ]);

        let pi = switcher
            .select(
                &paths,
                &RouteRequest {
                    preferred_engine: Some(EngineKind::Pi),
                    preferred_profile: Some("default".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            pi.isolated_env.get("PI_CODING_AGENT_DIR").map(String::as_str),
            Some(r"C:\Temp\aperture-test\accounts\pi\default")
        );

        let codex = switcher
            .select(
                &paths,
                &RouteRequest {
                    preferred_engine: Some(EngineKind::Codex),
                    preferred_profile: Some("default".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            codex.isolated_env.get("CODEX_HOME").map(String::as_str),
            Some(r"C:\Temp\aperture-test\accounts\codex\default")
        );
    }
}
