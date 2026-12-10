//! Session 与 Member（场次模型）：管理顶层任务会话、同级懒创建白板 `board.jsonl`
//! 以及单个成员槽位在多 CLI 引擎间的原生会话 ID 绑定映射。

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::infra::manifest::{Manifest, Value};
use crate::infra::paths::{
    AperturePaths, normalize_path, now_epoch_secs, strip_verbatim_prefix, validate_safe_id,
    write_text_file,
};
use crate::workspace::shared::SharedWorkspace;
use crate::workspace::worktree::{self, AllocateOptions};

static NEXT_SESSION_SEQ: AtomicU64 = AtomicU64::new(1);

/// 成员的工作空间档位（对齐 `/swarm` 的 `inherit` 与 `share` 分档）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkspaceMode {
    /// 直接共用主工作区目录（适合调研、代码审阅或单用主线）。
    #[default]
    Inherit,
    /// 分配独占 Git Worktree（适合并行修改或独立隔离实验）。
    Share,
}

impl WorkspaceMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inherit => "inherit",
            Self::Share => "share",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "inherit" => Ok(Self::Inherit),
            "share" => Ok(Self::Share),
            other => Err(format!(
                "invalid workspace mode `{other}` (expected `inherit` or `share`)"
            )),
        }
    }
}

/// 会话内的一个成员槽位：持有固定的物理场地（直连主仓或独占 Worktree），
/// 不写死绑定某一家 CLI，由 `EngineSwitcher` 按轮次动态切换上场引擎。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub name: String,
    pub workspace_mode: WorkspaceMode,
    pub lease_id: Option<String>,
    /// 当前最近一次入驻该成员槽位运行的引擎名（如 `pi` / `codex` / `agy`）。
    pub active_engine: Option<String>,
    pub active_profile: Option<String>,
    /// 记录各家引擎在此成员上的原生会话 ID（例如 `codex -> thr_1`、`pi -> sess_2`），
    /// 切走后再切回来时可继续用对应引擎原生 `resume`。
    pub engine_bindings: BTreeMap<String, String>,
}

/// 顶层 Aperture 任务会话，持久化存储在 `~/.aperture/sessions/<session_id>/`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub session_id: String,
    pub project_id: String,
    pub project_root: PathBuf,
    pub created_at_epoch_secs: u64,
    pub members: Vec<Member>,
}

impl Session {
    /// 创建并保存一个新的顶层任务会话（按需懒创建 `board.jsonl`，单用时不生成白板文件）。
    pub fn create(
        paths: &AperturePaths,
        ws: &SharedWorkspace,
        session_id: Option<String>,
    ) -> Result<Self, String> {
        validate_safe_id(&ws.project_id, "project_id")?;
        let created_at = now_epoch_secs();
        let session_id = match session_id {
            Some(id) => {
                validate_safe_id(&id, "session_id")?;
                id
            }
            None => generate_session_id(created_at),
        };

        let session_file = paths.session_file(&session_id);
        if session_file.exists() {
            return Err(format!("session `{session_id}` already exists"));
        }

        let session = Self {
            session_id,
            project_id: ws.project_id.clone(),
            project_root: normalize_path(&ws.project_root),
            created_at_epoch_secs: created_at,
            members: Vec::new(),
        };
        session.save(paths)?;
        Ok(session)
    }

    /// 从 `~/.aperture/sessions/<session_id>/session.toml` 加载已有会话。
    pub fn load(paths: &AperturePaths, session_id: &str) -> Result<Self, String> {
        validate_safe_id(session_id, "session_id")?;
        let file = paths.session_file(session_id);
        let raw = fs::read_to_string(&file)
            .map_err(|e| format!("failed to read session {}: {e}", file.display()))?;
        let manifest = Manifest::from_toml(&raw)
            .map_err(|e| format!("invalid session manifest {}: {e}", file.display()))?;
        Self::from_manifest(&manifest)
    }

    /// 将当前会话状态保存到 `~/.aperture/sessions/<session_id>/session.toml`。
    pub fn save(&self, paths: &AperturePaths) -> Result<PathBuf, String> {
        validate_safe_id(&self.session_id, "session_id")?;
        let file = paths.session_file(&self.session_id);
        write_text_file(&file, &self.to_manifest().to_toml())?;
        Ok(file)
    }

    /// 列出本地所有已保存的会话，按创建时间和 ID 排序。
    pub fn list(paths: &AperturePaths) -> Result<Vec<Self>, String> {
        let dir = paths.sessions_dir();
        if !dir.is_dir() {
            return Ok(Vec::new());
        }
        let mut sessions = Vec::new();
        for entry in fs::read_dir(&dir)
            .map_err(|e| format!("failed to list sessions in {}: {e}", dir.display()))?
        {
            let entry = entry.map_err(|e| format!("dir entry error: {e}"))?;
            let path = entry.path();
            if path.is_dir() && path.join("session.toml").is_file() {
                if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                    sessions.push(Self::load(paths, name)?);
                }
            }
        }
        sessions.sort_by(|a, b| {
            a.created_at_epoch_secs
                .cmp(&b.created_at_epoch_secs)
                .then_with(|| a.session_id.cmp(&b.session_id))
        });
        Ok(sessions)
    }

    /// 返回当前会话对应的通信白板路径（`board.jsonl`）。
    pub fn board_path(&self, paths: &AperturePaths) -> PathBuf {
        paths.session_board_file(&self.session_id)
    }

    /// 懒创建白板文件：若 `board.jsonl` 尚不存在则创建空文件，已存在时绝不覆盖内容。
    pub fn ensure_board_file(&self, paths: &AperturePaths) -> Result<PathBuf, String> {
        let board = self.board_path(paths);
        if let Some(parent) = board.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create session dir {}: {e}", parent.display()))?;
        }
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&board)
            .map_err(|e| format!("failed to create board {}: {e}", board.display()))?;
        Ok(board)
    }

    /// 向会话中添加一个成员；若为 `Share` 模式则自动分配独占 Worktree，保存失败时自动回滚租约。
    pub fn add_member(
        &mut self,
        paths: &AperturePaths,
        ws: &SharedWorkspace,
        name: &str,
        mode: WorkspaceMode,
        allocate_opts: AllocateOptions,
    ) -> Result<&Member, String> {
        validate_safe_id(name, "member")?;
        if self.project_id != ws.project_id {
            return Err(format!(
                "workspace project `{}` does not match session project `{}`",
                ws.project_id, self.project_id
            ));
        }
        if self.members.iter().any(|m| m.name == name) {
            return Err(format!(
                "member `{name}` already exists in session `{}`",
                self.session_id
            ));
        }

        let lease_id = match mode {
            WorkspaceMode::Inherit => None,
            WorkspaceMode::Share => {
                let lease = worktree::allocate_worktree(paths, ws, allocate_opts)?;
                Some(lease.lease_id)
            }
        };

        self.members.push(Member {
            name: name.to_string(),
            workspace_mode: mode,
            lease_id: lease_id.clone(),
            active_engine: None,
            active_profile: None,
            engine_bindings: BTreeMap::new(),
        });

        if let Err(err) = self.save(paths) {
            self.members.pop();
            if let Some(id) = lease_id {
                let _ = worktree::release_worktree(paths, &self.project_id, &id);
            }
            return Err(err);
        }

        self.member(name)
            .ok_or_else(|| "newly inserted member missing".to_string())
    }

    pub fn member(&self, name: &str) -> Option<&Member> {
        self.members.iter().find(|m| m.name == name)
    }

    pub fn member_mut(&mut self, name: &str) -> Option<&mut Member> {
        self.members.iter_mut().find(|m| m.name == name)
    }

    /// 为指定成员记录或更新某个引擎对应的原生会话 ID，并持久化到磁盘。
    pub fn bind_native_session(
        &mut self,
        paths: &AperturePaths,
        member_name: &str,
        engine_key: &str,
        native_id: &str,
    ) -> Result<(), String> {
        validate_safe_id(engine_key, "engine_key")?;
        let member = self
            .member_mut(member_name)
            .ok_or_else(|| format!("member `{member_name}` not found"))?;
        member
            .engine_bindings
            .insert(engine_key.to_string(), native_id.to_string());
        self.save(paths)?;
        Ok(())
    }

    /// 记录成员最近一次运行的引擎与档案归属（以及可选的原生会话 ID），使 `session.toml` 清晰可见。
    pub fn record_engine_run(
        &mut self,
        paths: &AperturePaths,
        member_name: &str,
        engine_key: &str,
        profile_name: &str,
        native_id: Option<&str>,
    ) -> Result<(), String> {
        validate_safe_id(engine_key, "engine_key")?;
        validate_safe_id(profile_name, "profile_name")?;
        let member = self
            .member_mut(member_name)
            .ok_or_else(|| format!("member `{member_name}` not found"))?;
        member.active_engine = Some(engine_key.to_string());
        member.active_profile = Some(profile_name.to_string());
        if let Some(id) = native_id {
            member
                .engine_bindings
                .insert(engine_key.to_string(), id.to_string());
        }
        self.save(paths)?;
        Ok(())
    }

    /// 从会话中移除成员，并按需先安全回收它持有的 Worktree 租约。
    pub fn remove_member(
        &mut self,
        paths: &AperturePaths,
        member_name: &str,
        release_lease: bool,
    ) -> Result<(), String> {
        let pos = self
            .members
            .iter()
            .position(|m| m.name == member_name)
            .ok_or_else(|| format!("member `{member_name}` not found"))?;
        let lease_id = self.members[pos].lease_id.clone();

        if release_lease {
            if let Some(id) = &lease_id {
                worktree::release_worktree(paths, &self.project_id, id)?;
            }
        }

        self.members.remove(pos);
        self.save(paths)?;
        Ok(())
    }

    fn to_manifest(&self) -> Manifest {
        let mut m = Manifest::default();
        m.set_str("session_id", &self.session_id);
        m.set_str("project_id", &self.project_id);
        m.set_str(
            "project_root",
            strip_verbatim_prefix(&self.project_root)
                .to_string_lossy()
                .into_owned(),
        );
        m.set_u64("created_at_epoch_secs", self.created_at_epoch_secs);
        m.set_str_array(
            "members",
            self.members.iter().map(|mem| mem.name.clone()).collect(),
        );

        for mem in &self.members {
            let sec = format!("member.{}", mem.name);
            m.set_section_str(&sec, "workspace_mode", mem.workspace_mode.as_str());
            if let Some(lease) = &mem.lease_id {
                m.set_section_str(&sec, "lease_id", lease);
            }
            if let Some(engine) = &mem.active_engine {
                m.set_section_str(&sec, "active_engine", engine);
            }
            if let Some(profile) = &mem.active_profile {
                m.set_section_str(&sec, "active_profile", profile);
            }
            if !mem.engine_bindings.is_empty() {
                let bind_sec = format!("binding.{}", mem.name);
                for (engine, native_id) in &mem.engine_bindings {
                    m.set_section_str(&bind_sec, engine, native_id);
                }
            }
        }
        m
    }

    fn from_manifest(m: &Manifest) -> Result<Self, String> {
        let session_id = m.require_str("session_id")?;
        validate_safe_id(&session_id, "session_id")?;
        let project_id = m.require_str("project_id")?;
        validate_safe_id(&project_id, "project_id")?;
        let project_root = strip_verbatim_prefix(Path::new(&m.require_str("project_root")?));
        let created_at_epoch_secs = m.get_u64("created_at_epoch_secs").unwrap_or(0);
        let member_names = m
            .get_str_array("members")
            .map(|s| s.to_vec())
            .unwrap_or_default();

        let mut members = Vec::with_capacity(member_names.len());
        for name in member_names {
            validate_safe_id(&name, "member")?;
            let sec = m
                .section(&format!("member.{name}"))
                .ok_or_else(|| format!("missing [member.{name}] section"))?;
            let mode_raw = match sec.get("workspace_mode") {
                Some(Value::Str(s)) => s.as_str(),
                _ => return Err(format!("missing workspace_mode in [member.{name}]")),
            };
            let lease_id = match sec.get("lease_id") {
                Some(Value::Str(s)) => Some(s.clone()),
                _ => None,
            };
            let active_engine = match sec.get("active_engine") {
                Some(Value::Str(s)) => Some(s.clone()),
                _ => None,
            };
            let active_profile = match sec.get("active_profile") {
                Some(Value::Str(s)) => Some(s.clone()),
                _ => None,
            };

            let mut engine_bindings = BTreeMap::new();
            if let Some(bind_sec) = m.section(&format!("binding.{name}")) {
                for (k, v) in bind_sec {
                    if let Value::Str(s) = v {
                        engine_bindings.insert(k.clone(), s.clone());
                    }
                }
            }

            members.push(Member {
                name,
                workspace_mode: WorkspaceMode::parse(mode_raw)?,
                lease_id,
                active_engine,
                active_profile,
                engine_bindings,
            });
        }

        Ok(Self {
            session_id,
            project_id,
            project_root,
            created_at_epoch_secs,
            members,
        })
    }
}

fn generate_session_id(epoch_secs: u64) -> String {
    let seq = NEXT_SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    format!("sess-{epoch_secs}-{pid:x}-{seq:02x}")
}
