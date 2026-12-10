//! EngineSwitcher（切换者）：位于会话成员与底层 CLI 适配器之间的槽位路由、配置加载与号池选路层。

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::infra::paths::{AperturePaths, strip_verbatim_prefix, validate_safe_id};
use crate::infra::trace::TraceConfig;

/// 当前接入的四家 CLI 引擎（Pi / Codex / Agy / Claude Code）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineKind {
    Pi,
    Codex,
    Agy,
    Claude,
}

impl EngineKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pi => "pi",
            Self::Codex => "codex",
            Self::Agy => "agy",
            Self::Claude => "claude",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pi" => Ok(Self::Pi),
            "codex" => Ok(Self::Codex),
            "agy" => Ok(Self::Agy),
            "claude" | "cc" => Ok(Self::Claude),
            other => Err(format!(
                "unknown engine `{other}` (expected `pi`, `codex`, `agy`, or `claude`/`cc`)"
            )),
        }
    }

    /// 返回当前操作系统下该引擎默认的可执行文件名。
    pub fn default_binary(self) -> PathBuf {
        match self {
            Self::Pi => {
                if cfg!(windows) {
                    // Windows 下 `pi` 为 `.cmd` 封装脚本，已通过 Job Object 托管整棵进程树。
                    PathBuf::from("pi.cmd")
                } else {
                    PathBuf::from("pi")
                }
            }
            Self::Codex => PathBuf::from("codex"),
            Self::Agy => PathBuf::from("agy"),
            Self::Claude => PathBuf::from("claude"),
        }
    }
}

/// 最小调度与号池槽位单位（`engine:profile`）：
/// 单账号简写 `codex` 自动解析为 `codex:default`；多号池时直接表达 `codex:acct-1 -> codex:acct-2`。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EngineSlot {
    pub engine: EngineKind,
    pub profile: String,
}

impl EngineSlot {
    pub fn new(engine: EngineKind, profile: impl Into<String>) -> Self {
        Self {
            engine,
            profile: profile.into(),
        }
    }

    pub fn default_for(engine: EngineKind) -> Self {
        Self::new(engine, "default")
    }

    /// 解析 `engine` 或 `engine:profile` 格式字符串；缺省档案自动归为 `default`。
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if let Some((eng_raw, prof_raw)) = trimmed.split_once(':') {
            let engine = EngineKind::parse(eng_raw)?;
            let profile = prof_raw.trim();
            validate_safe_id(profile, "profile")?;
            Ok(Self::new(engine, profile))
        } else {
            Ok(Self::default_for(EngineKind::parse(trimmed)?))
        }
    }

    pub fn key(&self) -> String {
        format!("{}:{}", self.engine.as_str(), self.profile)
    }
}

impl fmt::Display for EngineSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.engine.as_str(), self.profile)
    }
}

impl Serialize for EngineSlot {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.key())
    }
}

impl<'de> Deserialize<'de> for EngineSlot {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// 单个命名引擎档案（默认档案名为 `default`，多账号池时可命名为 `acct-1`、`deepseek` 等）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineProfile {
    #[serde(default = "default_profile_name")]
    pub name: String,
    pub engine: EngineKind,
    pub binary: Option<PathBuf>,
    pub model: Option<String>,
    /// 为 `false` 时复用本机默认账号凭据（不生成多余的 `accounts/` 目录）；
    /// 为 `true` 时覆盖 `PI_CODING_AGENT_DIR` / `CODEX_HOME` / `CLAUDE_CONFIG_DIR` 做彻底号池隔离。
    #[serde(default)]
    pub isolated_home: bool,
    #[serde(default)]
    pub extra_env: BTreeMap<String, String>,
}

fn default_profile_name() -> String {
    "default".to_string()
}

/// 对应 `~/.aperture/config.toml` 的全局槽位顺序、轨迹开关与档案覆盖配置。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApertureConfig {
    /// 全局默认多槽位轮换顺序（支持 `["pi", "codex", "agy"]` 或 `["codex:acct-1", "codex:acct-2"]`）。
    #[serde(default)]
    pub default_order: Vec<EngineSlot>,
    /// 全链路轨迹看板默认开关（未来追求极致性能可设 `enabled = false` 零开销关闭）。
    #[serde(default)]
    pub trace: TraceConfig,
    /// 自定义档案覆盖列表：同 `(engine, name)` 会覆盖内置默认档案，其余名称会追加注册。
    #[serde(default)]
    pub profiles: Vec<EngineProfile>,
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

/// 引擎选择、多 CLI / 多号池轮换的统一扩展接口。
pub trait EngineSwitcher {
    fn select(&self, paths: &AperturePaths, req: &RouteRequest) -> Result<EngineTarget, String>;
    fn profiles(&self) -> &[EngineProfile];
}

/// 基于静态档案与可选 `config.toml` 的轻量槽位切换者。
#[derive(Debug, Clone)]
pub struct StaticSwitcher {
    profiles: Vec<EngineProfile>,
    default_order: Vec<EngineSlot>,
    trace_enabled: bool,
}

impl StaticSwitcher {
    pub fn new(profiles: Vec<EngineProfile>) -> Self {
        let mut order = Vec::new();
        for p in &profiles {
            push_unique_slot(&mut order, EngineSlot::new(p.engine, p.name.clone()));
        }
        Self {
            profiles,
            default_order: order,
            trace_enabled: true,
        }
    }

    /// 注册默认四家引擎的 `default` 档案，默认复用本机凭据并优先选 `pi:default`。
    pub fn default_tier1() -> Self {
        Self {
            profiles: default_tier1_profiles(),
            default_order: default_slot_order(),
            trace_enabled: true,
        }
    }

    /// 优先从 `~/.aperture/config.toml` 加载自定义槽位顺序、轨迹开关与档案覆盖；不存在时返回默认配置。
    pub fn load_or_default(paths: &AperturePaths) -> Result<Self, String> {
        let cfg_file = paths.config_file();
        if !cfg_file.is_file() {
            return Ok(Self::default_tier1());
        }
        let raw = fs::read_to_string(&cfg_file)
            .map_err(|e| format!("failed to read config {}: {e}", cfg_file.display()))?;
        let cfg: ApertureConfig = toml::from_str(&raw)
            .map_err(|e| format!("invalid config {}: {e}", cfg_file.display()))?;

        // 以内置四家默认档案为底座合并自定义覆盖，保证未覆写的引擎仍可开箱即用。
        let mut merged = default_tier1_profiles();
        for mut custom in cfg.profiles {
            custom.binary = custom.binary.map(|b| strip_verbatim_prefix(&b));
            if let Some(slot) = merged
                .iter_mut()
                .find(|p| p.engine == custom.engine && p.name == custom.name)
            {
                *slot = custom;
            } else {
                merged.push(custom);
            }
        }

        let mut order = Vec::new();
        for slot in cfg.default_order {
            push_unique_slot(&mut order, slot);
        }
        for slot in default_slot_order() {
            push_unique_slot(&mut order, slot);
        }

        Ok(Self {
            profiles: merged,
            default_order: order,
            trace_enabled: cfg.trace.enabled,
        })
    }

    pub fn default_order(&self) -> &[EngineSlot] {
        &self.default_order
    }

    pub fn trace_enabled(&self) -> bool {
        self.trace_enabled
    }

    /// 生成单轮执行的候选槽位队列（去重保序）：
    /// - `auto_rotate == true`：先首选或当前槽位，再接 `fallbacks`，最后补齐 `default_order` 其余槽位；
    /// - `auto_rotate == false`：锁定首选/当前槽位，仅当显式传入 `fallbacks` 时追加备选槽位。
    pub fn candidate_slots(
        &self,
        preferred: Option<&EngineSlot>,
        active: Option<&EngineSlot>,
        fallbacks: &[EngineSlot],
        auto_rotate: bool,
    ) -> Vec<EngineSlot> {
        let mut queue = Vec::new();
        let primary = preferred
            .cloned()
            .or_else(|| active.cloned())
            .or_else(|| self.default_order.first().cloned())
            .or_else(|| {
                self.profiles
                    .first()
                    .map(|p| EngineSlot::new(p.engine, p.name.clone()))
            });

        if let Some(first) = primary {
            push_unique_slot(&mut queue, first);
        }
        for fb in fallbacks {
            push_unique_slot(&mut queue, fb.clone());
        }
        if auto_rotate {
            for slot in &self.default_order {
                push_unique_slot(&mut queue, slot.clone());
            }
        }
        queue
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
            (None, None) => {
                if let Some(first_slot) = self.default_order.first() {
                    if let Some(p) = self
                        .profiles
                        .iter()
                        .find(|p| p.engine == first_slot.engine && p.name == first_slot.profile)
                    {
                        return Ok(p);
                    }
                }
                self.profiles
                    .first()
                    .ok_or_else(|| "no engine profiles configured".to_string())
            }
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

fn push_unique_slot(list: &mut Vec<EngineSlot>, slot: EngineSlot) {
    if !list.contains(&slot) {
        list.push(slot);
    }
}

fn default_slot_order() -> Vec<EngineSlot> {
    vec![
        EngineSlot::default_for(EngineKind::Pi),
        EngineSlot::default_for(EngineKind::Codex),
        EngineSlot::default_for(EngineKind::Agy),
        EngineSlot::default_for(EngineKind::Claude),
    ]
}

fn default_tier1_profiles() -> Vec<EngineProfile> {
    vec![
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
        EngineProfile {
            name: "default".to_string(),
            engine: EngineKind::Claude,
            binary: None,
            model: None,
            isolated_home: false,
            extra_env: BTreeMap::new(),
        },
    ]
}

/// 仅当开启 `isolated_home` 时才拼装独立账号目录 `accounts/<引擎>/<档案>/`；
/// 平时复用本机登录态，原生会话文件由 `launch.rs` 统一归档到对应 `sessions/<id>/native/` 下。
fn build_isolated_env(paths: &AperturePaths, profile: &EngineProfile) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    if profile.isolated_home {
        let home =
            strip_verbatim_prefix(&paths.engine_home_dir(profile.engine.as_str(), &profile.name));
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
            EngineKind::Claude => {
                env.insert("CLAUDE_CONFIG_DIR".to_string(), home_str);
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
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn slot_parsing_and_host_auth_defaults() {
        assert_eq!(EngineSlot::parse("pi").unwrap(), EngineSlot::new(EngineKind::Pi, "default"));
        assert_eq!(EngineSlot::parse("cc").unwrap(), EngineSlot::new(EngineKind::Claude, "default"));
        assert_eq!(EngineSlot::parse("cc:acct-1").unwrap(), EngineSlot::new(EngineKind::Claude, "acct-1"));
        assert_eq!(
            EngineSlot::parse("codex:acct-1").unwrap(),
            EngineSlot::new(EngineKind::Codex, "acct-1")
        );
        assert!(EngineSlot::parse("codex:../bad").is_err());

        let paths = AperturePaths::from_root(r"C:\Temp\aperture-test");
        let switcher = StaticSwitcher::default_tier1();
        let pi = switcher
            .select(&paths, &RouteRequest {
                preferred_engine: Some(EngineKind::Pi),
                preferred_profile: Some("default".into()),
                model_override: Some("deepseek/deepseek-chat".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(pi.engine, EngineKind::Pi);
        assert_eq!(pi.profile_name, "default");
        assert!(pi.isolated_env.is_empty());
    }

    #[test]
    fn isolated_home_profile_uses_clean_account_paths() {
        let paths = AperturePaths::from_root(r"C:\Temp\aperture-test");
        let switcher = StaticSwitcher::new(vec![
            EngineProfile {
                name: "acct-1".into(), engine: EngineKind::Codex, binary: None,
                model: None, isolated_home: true, extra_env: BTreeMap::new(),
            },
            EngineProfile {
                name: "acct-2".into(), engine: EngineKind::Codex, binary: None,
                model: None, isolated_home: true, extra_env: BTreeMap::new(),
            },
            EngineProfile {
                name: "cc-1".into(), engine: EngineKind::Claude, binary: None,
                model: None, isolated_home: true, extra_env: BTreeMap::new(),
            },
        ]);
        let a1 = switcher
            .select(&paths, &RouteRequest {
                preferred_engine: Some(EngineKind::Codex),
                preferred_profile: Some("acct-1".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            a1.isolated_env.get("CODEX_HOME").map(String::as_str),
            Some(r"C:\Temp\aperture-test\accounts\codex\acct-1")
        );
        let cc1 = switcher
            .select(&paths, &RouteRequest {
                preferred_engine: Some(EngineKind::Claude),
                preferred_profile: Some("cc-1".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            cc1.isolated_env.get("CLAUDE_CONFIG_DIR").map(String::as_str),
            Some(r"C:\Temp\aperture-test\accounts\claude\cc-1")
        );
    }

    #[test]
    fn config_toml_loads_multi_account_slots_and_trace_flag() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let home = std::env::temp_dir().join(format!("aperture-cfg-unit-{nanos}"));
        let paths = AperturePaths::from_root(&home);
        fs::create_dir_all(&home).unwrap();
        fs::write(
            paths.config_file(),
            r#"
default_order = ["codex:acct-1", "codex:acct-2", "agy"]

[trace]
enabled = false

[[profiles]]
name = "acct-1"
engine = "codex"
model = "o3"
isolated_home = true

[[profiles]]
name = "acct-2"
engine = "codex"
isolated_home = true
"#,
        )
        .unwrap();

        let switcher = StaticSwitcher::load_or_default(&paths).unwrap();
        assert!(!switcher.trace_enabled());
        assert_eq!(switcher.default_order()[0], EngineSlot::parse("codex:acct-1").unwrap());
        assert_eq!(switcher.default_order()[1], EngineSlot::parse("codex:acct-2").unwrap());
        assert_eq!(switcher.default_order()[2], EngineSlot::parse("agy:default").unwrap());

        let locked = switcher.candidate_slots(
            Some(&EngineSlot::default_for(EngineKind::Pi)),
            Some(&EngineSlot::parse("codex:acct-1").unwrap()),
            &[],
            false,
        );
        assert_eq!(locked, vec![EngineSlot::default_for(EngineKind::Pi)]);

        let rotated = switcher.candidate_slots(
            None,
            Some(&EngineSlot::parse("codex:acct-1").unwrap()),
            &[],
            true,
        );
        assert_eq!(rotated[0], EngineSlot::parse("codex:acct-1").unwrap());
        assert_eq!(rotated[1], EngineSlot::parse("codex:acct-2").unwrap());

        let _ = fs::remove_dir_all(&home);
    }
}
