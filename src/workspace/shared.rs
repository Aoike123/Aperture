//! SharedWorkspace（场地基座）：项目级公共继承规则，供所有 CLI 引擎复用。

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::infra::git;
use crate::infra::paths::{
    AperturePaths, compute_project_id, normalize_path, strip_verbatim_prefix,
    validate_relative_subpath, validate_safe_id, write_text_file,
};

/// 主工作区存在未提交改动时，新分配 Worktree 的默认基线策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DirtyPolicy {
    /// 默认从干净的 `HEAD` 拉取新 Worktree（需要时再通过参数显式带入脏区）。
    #[default]
    CleanHead,
    /// 将主工作区当前未提交改动快照一起带入新 Worktree。
    IncludeDirty,
}

/// 每个会话与 CLI 引擎共同继承的依赖与环境变量规范。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InheritanceSpec {
    /// 以 Windows Junction（或 Unix 软链）零拷贝复用的大依赖目录，如 `node_modules`、`.venv`。
    #[serde(default)]
    pub junction_dirs: Vec<String>,
    /// 以独立副本形式拷贝进 Worktree 的小配置文件，如 `.env`、`.env.local`。
    #[serde(default)]
    pub copy_paths: Vec<String>,
    /// 未显式传参时默认使用的脏工作区处理策略。
    #[serde(default)]
    pub default_dirty_policy: DirtyPolicy,
    /// 注入给子进程的公共环境变量（例如共享 Rust 编译缓存 `CARGO_TARGET_DIR`）。
    #[serde(default)]
    pub shared_env: BTreeMap<String, String>,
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
            default_dirty_policy: DirtyPolicy::CleanHead,
            shared_env,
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

/// 扁平化 TOML 落盘视图：标量与数组置前、`[shared_env]` 表置后，保持文件格式整洁可读。
#[derive(Serialize, Deserialize)]
struct WorkspaceDoc {
    project_id: String,
    project_root: PathBuf,
    #[serde(default)]
    extra_dirs: Vec<PathBuf>,
    #[serde(default)]
    junction_dirs: Vec<String>,
    #[serde(default)]
    copy_paths: Vec<String>,
    #[serde(default)]
    default_dirty_policy: DirtyPolicy,
    #[serde(default)]
    shared_env: BTreeMap<String, String>,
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
        let doc = WorkspaceDoc {
            project_id: self.project_id.clone(),
            project_root: normalize_path(&self.project_root),
            extra_dirs: self.extra_dirs.iter().map(|p| normalize_path(p)).collect(),
            junction_dirs: self.inheritance.junction_dirs.clone(),
            copy_paths: self.inheritance.copy_paths.clone(),
            default_dirty_policy: self.inheritance.default_dirty_policy,
            shared_env: self.inheritance.shared_env.clone(),
        };
        let toml_text = toml::to_string_pretty(&doc)
            .map_err(|e| format!("failed to serialize workspace {}: {e}", self.project_id))?;
        let file = paths.workspace_file(&self.project_id);
        write_text_file(&file, &toml_text)?;
        Ok(file)
    }

    /// 按 `project_id` 从磁盘加载已保存的工作空间配置。
    pub fn load(paths: &AperturePaths, project_id: &str) -> Result<Self, String> {
        validate_safe_id(project_id, "project_id")?;
        let file = paths.workspace_file(project_id);
        let raw = fs::read_to_string(&file)
            .map_err(|e| format!("failed to read workspace {}: {e}", file.display()))?;
        let doc: WorkspaceDoc = toml::from_str(&raw)
            .map_err(|e| format!("invalid workspace manifest {}: {e}", file.display()))?;
        validate_safe_id(&doc.project_id, "project_id")?;
        let ws = Self {
            project_id: doc.project_id,
            project_root: normalize_path(&doc.project_root),
            extra_dirs: doc
                .extra_dirs
                .into_iter()
                .map(|p| strip_verbatim_prefix(&p))
                .collect(),
            inheritance: InheritanceSpec {
                junction_dirs: doc.junction_dirs,
                copy_paths: doc.copy_paths,
                default_dirty_policy: doc.default_dirty_policy,
                shared_env: doc.shared_env,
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
