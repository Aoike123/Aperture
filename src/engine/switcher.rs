//! EngineSwitcher（切换者）：位于会话成员与底层 CLI 适配器之间的路由与隔离层。

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::infra::paths::{AperturePaths, strip_verbatim_prefix};

/// 首期支持的三家 CLI 引擎（Claude / DSH 留待后续扩展）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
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
                    // Windows 下 `pi` 为 `.cmd` 封装脚本，M0b 需配合 Job Object 托管进程树。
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

/// 单个命名引擎档案（可对应默认入口、特定 API Provider 或独立账号槽位）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineProfile {
    pub name: String,
    pub engine: EngineKind,
    pub binary: Option<PathBuf>,
    pub model: Option<String>,
    pub extra_env: BTreeMap<String, String>,
}

/// 会话/运行时向 [`EngineSwitcher::select`] 发起的选路请求。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RouteRequest {
    pub preferred_engine: Option<EngineKind>,
    pub preferred_profile: Option<String>,
    pub member_name: String,
}

/// 切换者为单轮调用解析出的目标引擎与独立隔离环境。
#[derive(Debug, Clone, PartialEq, Eq)]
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

    /// 注册首期默认三引擎档案（`pi`、`codex`、`agy`），默认优先选 `pi`。
    pub fn default_tier1() -> Self {
        Self::new(vec![
            EngineProfile {
                name: "pi".to_string(),
                engine: EngineKind::Pi,
                binary: None,
                model: None,
                extra_env: BTreeMap::new(),
            },
            EngineProfile {
                name: "codex".to_string(),
                engine: EngineKind::Codex,
                binary: None,
                model: None,
                extra_env: BTreeMap::new(),
            },
            EngineProfile {
                name: "agy".to_string(),
                engine: EngineKind::Agy,
                binary: None,
                model: None,
                extra_env: BTreeMap::new(),
            },
        ])
    }

    fn resolve_profile(&self, req: &RouteRequest) -> Result<&EngineProfile, String> {
        if let Some(profile_name) = &req.preferred_profile {
            let found = self
                .profiles
                .iter()
                .find(|p| p.name == *profile_name)
                .ok_or_else(|| format!("engine profile `{profile_name}` is not registered"))?;
            if let Some(engine) = req.preferred_engine {
                if found.engine != engine {
                    return Err(format!(
                        "profile `{profile_name}` belongs to `{}`, not `{}`",
                        found.engine.as_str(),
                        engine.as_str()
                    ));
                }
            }
            return Ok(found);
        }

        if let Some(engine) = req.preferred_engine {
            return self
                .profiles
                .iter()
                .find(|p| p.engine == engine)
                .ok_or_else(|| format!("no profile registered for engine `{}`", engine.as_str()));
        }

        self.profiles
            .first()
            .ok_or_else(|| "no engine profiles configured".to_string())
    }
}

impl EngineSwitcher for StaticSwitcher {
    fn select(&self, paths: &AperturePaths, req: &RouteRequest) -> Result<EngineTarget, String> {
        let profile = self.resolve_profile(req)?;
        let binary_hint = profile
            .binary
            .clone()
            .unwrap_or_else(|| profile.engine.default_binary());
        let isolated_env = build_isolated_env(paths, profile);

        Ok(EngineTarget {
            profile_name: profile.name.clone(),
            engine: profile.engine,
            binary_hint,
            model: profile.model.clone(),
            isolated_env,
        })
    }

    fn profiles(&self) -> &[EngineProfile] {
        &self.profiles
    }
}

/// 为每家引擎拼装独立的配置与会话隔离环境变量，落点均位于 `~/.aperture/accounts/`。
fn build_isolated_env(paths: &AperturePaths, profile: &EngineProfile) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    let home = strip_verbatim_prefix(&paths.engine_home_dir(profile.engine.as_str(), &profile.name));
    let home_str = home.to_string_lossy().into_owned();

    match profile.engine {
        EngineKind::Pi => {
            env.insert("PI_CODING_AGENT_DIR".to_string(), home_str);
            let sessions_dir = strip_verbatim_prefix(&home.join("sessions"));
            env.insert(
                "PI_CODING_AGENT_SESSION_DIR".to_string(),
                sessions_dir.to_string_lossy().into_owned(),
            );
        }
        EngineKind::Codex => {
            env.insert("CODEX_HOME".to_string(), home_str);
        }
        EngineKind::Agy => {
            env.insert("APERTURE_AGY_PROFILE_DIR".to_string(), home_str);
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
    fn static_switcher_routes_all_tier1_engines_with_isolated_env() {
        let paths = AperturePaths::from_root(r"C:\Temp\aperture-test");
        let switcher = StaticSwitcher::default_tier1();

        let pi = switcher
            .select(
                &paths,
                &RouteRequest {
                    preferred_engine: Some(EngineKind::Pi),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(pi.engine, EngineKind::Pi);
        assert!(pi.isolated_env.contains_key("PI_CODING_AGENT_DIR"));
        assert!(pi.isolated_env.contains_key("PI_CODING_AGENT_SESSION_DIR"));

        let codex = switcher
            .select(
                &paths,
                &RouteRequest {
                    preferred_engine: Some(EngineKind::Codex),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(codex.engine, EngineKind::Codex);
        assert!(codex.isolated_env.contains_key("CODEX_HOME"));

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
        assert!(agy.isolated_env.contains_key("APERTURE_AGY_PROFILE_DIR"));
    }
}
