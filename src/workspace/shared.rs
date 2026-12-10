//! SharedWorkspace（场地基座）：项目级公共继承规则，供所有 CLI 引擎复用。

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::infra::git;
use crate::infra::manifest::{Manifest, Value};
use crate::infra::paths::{
    AperturePaths, compute_project_id, normalize_path, strip_verbatim_prefix,
    validate_relative_subpath, validate_safe_id, write_text_file,
};

/// 主工作区存在未提交改动时，新分配 Worktree 的默认基线策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DirtyPolicy {
    /// 默认从干净的 `HEAD` 拉取新 Worktree（需要时再通过参数显式带入脏区）。
    #[default]
    CleanHead,
    /// 将主工作区当前未提交改动快照一起带入新 Worktree。
    IncludeDirty,
}

impl DirtyPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CleanHead => "clean_head",
            Self::IncludeDirty => "include_dirty",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "clean_head" => Ok(Self::CleanHead),
            "include_dirty" => Ok(Self::IncludeDirty),
            other => Err(format!("unknown dirty policy `{other}`")),
        }
    }
}

/// 每个会话与 CLI 引擎共同继承的依赖与环境变量规范。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InheritanceSpec {
    /// 以 Windows Junction（或 Unix 软链）零拷贝复用的大依赖目录，如 `node_modules`、`.venv`。
    pub junction_dirs: Vec<String>,
    /// 以独立副本形式拷贝进 Worktree 的小配置文件，如 `.env`、`.env.local`。
    pub copy_paths: Vec<String>,
    /// 注入给子进程的公共环境变量（例如共享 Rust 编译缓存 `CARGO_TARGET_DIR`）。
    pub shared_env: BTreeMap<String, String>,
    /// 未显式传参时默认使用的脏工作区处理策略。
    pub default_dirty_policy: DirtyPolicy,
}

impl InheritanceSpec {
    /// 根据仓库内容自动生成默认继承规则（若存在 `Cargo.toml` 则自动共享 `CARGO_TARGET_DIR`）。
    pub fn default_for_repo(repo_root: &Path) -> Self {
        let mut shared_env = BTreeMap::new();
        if repo_root.join("Cargo.toml").is_file() {
            let target_dir = normalize_path(&repo_root.join("target"));
            shared_env.insert(
                "CARGO_TARGET_DIR".to_string(),
                target_dir.to_string_lossy().into_owned(),
            );
        }
        Self {
            junction_dirs: vec!["node_modules".to_string(), ".venv".to_string()],
            copy_paths: vec![".env".to_string(), ".env.local".to_string()],
            shared_env,
            default_dirty_policy: DirtyPolicy::CleanHead,
        }
    }

    /// 校验所有配置的挂载/拷贝路径均严格限制在 Worktree 相对边界之内。
    pub fn validate(&self) -> Result<(), String> {
        for rel in &self.junction_dirs {
            validate_relative_subpath(rel)?;
        }
        for rel in &self.copy_paths {
            validate_relative_subpath(rel)?;
        }
        Ok(())
    }
}

/// 保存在 `~/.aperture/workspaces/<project_id>.toml` 中的项目级公共工作空间配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedWorkspace {
    pub project_id: String,
    /// 唯一的 Git 主仓锚点（决定 Worktree 来源与默认工作目录）。
    pub project_root: PathBuf,
    /// 可选附加工作目录数组（例如多仓重构时的关联后端/公共库目录，默认空 `[]`）。
    pub extra_dirs: Vec<PathBuf>,
    pub inheritance: InheritanceSpec,
}

impl SharedWorkspace {
    /// 为已知 Git 根目录构造内存默认配置（不读写磁盘）。
    pub fn default_for_repo(repo_root: &Path) -> Self {
        let root = normalize_path(repo_root);
        let project_id = compute_project_id(&root);
        let inheritance = InheritanceSpec::default_for_repo(&root);
        Self {
            project_id,
            project_root: root,
            extra_dirs: Vec::new(),
            inheritance,
        }
    }

    /// 向当前公共工作空间追加一个关联文件夹（自动规范化并去重，跳过主仓自身）。
    pub fn add_extra_dir(&mut self, dir: &Path) -> Result<(), String> {
        if !dir.is_dir() {
            return Err(format!("extra directory does not exist: {}", dir.display()));
        }
        let normalized = normalize_path(dir);
        if normalized == normalize_path(&self.project_root) {
            return Ok(());
        }
        if !self.extra_dirs.iter().any(|existing| existing == &normalized) {
            self.extra_dirs.push(normalized);
        }
        Ok(())
    }

    /// 探测 `target_dir` 所属的 Git 仓库；若本地已有保存的工作空间配置则直接加载，
    /// 否则生成默认配置，且绝不向业务仓库写入任何文件。
    pub fn discover_or_load(paths: &AperturePaths, target_dir: &Path) -> Result<Self, String> {
        let root = git::repo_root(target_dir)?;
        let project_id = compute_project_id(&root);
        let ws_file = paths.workspace_file(&project_id);
        if ws_file.is_file() {
            Self::load(paths, &project_id)
        } else {
            Ok(Self::default_for_repo(&root))
        }
    }

    /// 将当前工作空间配置保存到 `~/.aperture/workspaces/<project_id>.toml`。
    pub fn save(&self, paths: &AperturePaths) -> Result<PathBuf, String> {
        validate_safe_id(&self.project_id, "project_id")?;
        self.inheritance.validate()?;
        let file = paths.workspace_file(&self.project_id);
        write_text_file(&file, &self.to_manifest().to_toml())?;
        Ok(file)
    }

    /// 按 `project_id` 从磁盘加载已保存的工作空间配置。
    pub fn load(paths: &AperturePaths, project_id: &str) -> Result<Self, String> {
        validate_safe_id(project_id, "project_id")?;
        let file = paths.workspace_file(project_id);
        let raw = fs::read_to_string(&file)
            .map_err(|e| format!("failed to read workspace {}: {e}", file.display()))?;
        let manifest = Manifest::from_toml(&raw)
            .map_err(|e| format!("invalid workspace manifest {}: {e}", file.display()))?;
        Self::from_manifest(&manifest)
    }

    fn to_manifest(&self) -> Manifest {
        let mut m = Manifest::default();
        m.set_str("project_id", &self.project_id);
        m.set_str(
            "project_root",
            normalize_path(&self.project_root)
                .to_string_lossy()
                .into_owned(),
        );
        m.set_str_array(
            "extra_dirs",
            self.extra_dirs
                .iter()
                .map(|p| normalize_path(p).to_string_lossy().into_owned())
                .collect(),
        );
        m.set_str_array("junction_dirs", self.inheritance.junction_dirs.clone());
        m.set_str_array("copy_paths", self.inheritance.copy_paths.clone());
        m.set_str(
            "default_dirty_policy",
            self.inheritance.default_dirty_policy.as_str(),
        );
        for (k, v) in &self.inheritance.shared_env {
            m.set_section_str("shared_env", k, v);
        }
        m
    }

    fn from_manifest(m: &Manifest) -> Result<Self, String> {
        let project_id = m.require_str("project_id")?;
        validate_safe_id(&project_id, "project_id")?;
        let project_root = normalize_path(Path::new(&m.require_str("project_root")?));
        let extra_dirs = m
            .get_str_array("extra_dirs")
            .map(|arr| {
                arr.iter()
                    .map(|s| strip_verbatim_prefix(Path::new(s)))
                    .collect()
            })
            .unwrap_or_default();
        let junction_dirs = m
            .get_str_array("junction_dirs")
            .map(|s| s.to_vec())
            .unwrap_or_default();
        let copy_paths = m
            .get_str_array("copy_paths")
            .map(|s| s.to_vec())
            .unwrap_or_default();
        let default_dirty_policy = match m.get_str("default_dirty_policy") {
            Some(raw) => DirtyPolicy::parse(raw)?,
            None => DirtyPolicy::CleanHead,
        };

        let mut shared_env = BTreeMap::new();
        if let Some(table) = m.section("shared_env") {
            for (k, v) in table {
                if let Value::Str(s) = v {
                    shared_env.insert(k.clone(), s.clone());
                }
            }
        }

        let ws = Self {
            project_id,
            project_root,
            extra_dirs,
            inheritance: InheritanceSpec {
                junction_dirs,
                copy_paths,
                shared_env,
                default_dirty_policy,
            },
        };
        ws.inheritance.validate()?;
        Ok(ws)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn default_workspace_sets_cargo_target_dir_and_roundtrips() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("aperture-ws-unit-{unique}"));
        let repo = base.join("repo");
        let extra = base.join("shared-api");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&extra).unwrap();
        fs::write(repo.join("Cargo.toml"), "[package]\nname=\"demo\"\n").unwrap();

        let paths = AperturePaths::from_root(base.join("aperture-home"));
        let mut ws = SharedWorkspace::default_for_repo(&repo);
        ws.add_extra_dir(&extra).expect("extra dir should attach");
        assert_eq!(ws.extra_dirs.len(), 1);
        assert!(ws.inheritance.shared_env.contains_key("CARGO_TARGET_DIR"));

        ws.save(&paths).expect("save should succeed");
        let loaded = SharedWorkspace::load(&paths, &ws.project_id).expect("load should succeed");
        assert_eq!(loaded, ws);

        let _ = fs::remove_dir_all(&base);
    }
}
