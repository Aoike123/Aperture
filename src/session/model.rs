//! Session 与 Member（场次模型）：管理顶层任务会话、同级懒创建白板 `board.jsonl`
//! 以及单个成员槽位在多 CLI 引擎间的原生会话 ID 绑定映射。

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::infra::paths::{
    AperturePaths, normalize_path, now_epoch_secs, strip_verbatim_prefix, validate_safe_id,
    write_text_file,
};
use crate::workspace::shared::SharedWorkspace;
use crate::workspace::worktree::{self, AllocateOptions};

static NEXT_SESSION_SEQ: AtomicU64 = AtomicU64::new(1);

/// 成员的工作空间档位（对齐 `/swarm` 的 `inherit` 与 `share` 分档）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub name: String,
    pub workspace_mode: WorkspaceMode,
    pub lease_id: Option<String>,
    /// 当前最近一次入驻该成员槽位运行的引擎名（如 `pi` / `codex` / `agy`）。
    pub active_engine: Option<String>,
    pub active_profile: Option<String>,
    /// 按 `engine:profile` 槽位记录各账号/引擎在此成员上的原生会话 ID（例如 `codex:acct-1 -> thr_1`），
    /// 同号续聊直通原生 `resume`，多账号互不串号。（表字段必须置后以符合 TOML 规则。）
    #[serde(default)]
    pub engine_bindings: BTreeMap<String, String>,
    /// 记录各 `engine:profile` 槽位已原生同步到的最新对话序号 `transcript.seq`，
    /// 同槽位续聊零注入；切槽位或切回旧槽位时只补缺失的增量轮次。
    #[serde(default)]
    pub slot_synced_seq: BTreeMap<String, u64>,
}

/// 拼装精确的槽位键（`engine:profile`），彻底隔离同一引擎下多账号的原生会话绑定。
pub fn slot_binding_key(engine_key: &str, profile_name: &str) -> String {
    format!("{engine_key}:{profile_name}")
}

impl Member {
    /// 查询成员在指定 `engine:profile` 槽位上绑定的原生会话 ID（仅在 `default` 档案兼容旧版单引擎键）。
    pub fn native_session_for(&self, engine_key: &str, profile_name: &str) -> Option<&str> {
        let exact_key = slot_binding_key(engine_key, profile_name);
        if let Some(id) = self.engine_bindings.get(&exact_key) {
            return Some(id.as_str());
        }
        if profile_name == "default" {
            return self.engine_bindings.get(engine_key).map(String::as_str);
        }
        None
    }

    /// 读取指定 `engine:profile` 槽位已覆盖到的最近对话账本序号 `seq`。
    pub fn synced_seq_for(&self, engine_key: &str, profile_name: &str) -> u64 {
        let exact_key = slot_binding_key(engine_key, profile_name);
        self.slot_synced_seq.get(&exact_key).copied().unwrap_or(0)
    }
}

/// 顶层 Aperture 任务会话，持久化存储在 `~/.aperture/sessions/<session_id>/`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub session_id: String,
    pub project_id: String,
    pub project_root: PathBuf,
    #[serde(default)]
    pub created_at_epoch_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default)]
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
            title: None,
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
        let mut session: Self = toml::from_str(&raw)
            .map_err(|e| format!("invalid session manifest {}: {e}", file.display()))?;
        validate_safe_id(&session.session_id, "session_id")?;
        validate_safe_id(&session.project_id, "project_id")?;
        session.project_root = strip_verbatim_prefix(&session.project_root);
        for member in &session.members {
            validate_safe_id(&member.name, "member")?;
        }
        Ok(session)
    }

    /// 将当前会话状态保存到 `~/.aperture/sessions/<session_id>/session.toml`。
    pub fn save(&self, paths: &AperturePaths) -> Result<PathBuf, String> {
        validate_safe_id(&self.session_id, "session_id")?;
        let toml_text = toml::to_string_pretty(self)
            .map_err(|e| format!("failed to serialize session {}: {e}", self.session_id))?;
        let file = paths.session_file(&self.session_id);
        write_text_file(&file, &toml_text)?;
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

    /// 返回当前会话预留的白板路径（M1 单人切换不主动创建或暴露）。
    pub fn board_path(&self, paths: &AperturePaths) -> PathBuf {
        paths.session_board_file(&self.session_id)
    }

    /// 返回当前会话的纯净可见对话账本路径（`transcript.jsonl`）。
    pub fn transcript_path(&self, paths: &AperturePaths) -> PathBuf {
        paths.session_transcript_file(&self.session_id)
    }

    /// 返回当前会话的轨迹看板日志路径（`trace.jsonl`）。
    pub fn trace_path(&self, paths: &AperturePaths) -> PathBuf {
        paths.session_trace_file(&self.session_id)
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
            slot_synced_seq: BTreeMap::new(),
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

    /// 为指定成员记录或更新某个引擎/槽位对应的原生会话 ID，并持久化到磁盘。
    pub fn bind_native_session(
        &mut self,
        paths: &AperturePaths,
        member_name: &str,
        binding_key: &str,
        native_id: &str,
    ) -> Result<(), String> {
        validate_binding_key(binding_key)?;
        let member = self
            .member_mut(member_name)
            .ok_or_else(|| format!("member `{member_name}` not found"))?;
        member
            .engine_bindings
            .insert(binding_key.to_string(), native_id.to_string());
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
        self.record_slot_turn(
            paths,
            member_name,
            engine_key,
            profile_name,
            native_id,
            None,
        )
    }

    /// 按 `engine:profile` 槽位记录运行归属、原生会话 ID 与已同步对话序号 `transcript.seq`。
    pub fn record_slot_turn(
        &mut self,
        paths: &AperturePaths,
        member_name: &str,
        engine_key: &str,
        profile_name: &str,
        native_id: Option<&str>,
        synced_seq: Option<u64>,
    ) -> Result<(), String> {
        validate_safe_id(engine_key, "engine_key")?;
        validate_safe_id(profile_name, "profile_name")?;
        let slot_key = slot_binding_key(engine_key, profile_name);
        let member = self
            .member_mut(member_name)
            .ok_or_else(|| format!("member `{member_name}` not found"))?;
        member.active_engine = Some(engine_key.to_string());
        member.active_profile = Some(profile_name.to_string());
        if let Some(id) = native_id {
            member.engine_bindings.insert(slot_key.clone(), id.to_string());
        }
        if let Some(seq) = synced_seq {
            member.slot_synced_seq.insert(slot_key, seq);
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

    /// 设置或清空会话标题（自动折叠换行、截断至 80 字符边界并持久化到 `session.toml`）。
    pub fn set_title(
        &mut self,
        paths: &AperturePaths,
        title: Option<String>,
    ) -> Result<(), String> {
        self.title = title.and_then(|raw| {
            let collapsed = raw
                .replace(['\r', '\n'], " ")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if collapsed.is_empty() {
                None
            } else {
                Some(collapsed.chars().take(80).collect())
            }
        });
        self.save(paths)?;
        Ok(())
    }

    /// 从首轮用户输入推导简洁会话标题（取首个非空有效行，剥离前导 `#`/空白，超 44 字符安全截断加 `...`）。
    pub fn derive_title_from_prompt(prompt: &str) -> Option<String> {
        let first_line = prompt.lines().find_map(|line| {
            let cleaned = line
                .trim()
                .trim_start_matches(|c: char| c == '#' || c.is_whitespace())
                .trim();
            (!cleaned.is_empty()).then_some(cleaned)
        })?;
        let mut chars = first_line.chars();
        let prefix: String = chars.by_ref().take(44).collect();
        if chars.next().is_some() {
            Some(format!("{prefix}..."))
        } else {
            Some(prefix)
        }
    }

    /// 删除指定会话：先安全释放其下所有成员持有的 Worktree 租约（含卸载 Junction），再移除会话目录。
    pub fn delete(paths: &AperturePaths, session_id: &str) -> Result<bool, String> {
        validate_safe_id(session_id, "session_id")?;
        let session_file = paths.session_file(session_id);
        let session_dir = paths.session_dir(session_id);
        if !session_file.is_file() && !session_dir.exists() {
            return Ok(false);
        }
        if session_file.is_file()
            && let Ok(session) = Self::load(paths, session_id)
        {
            for member in &session.members {
                if let Some(lease_id) = &member.lease_id {
                    let _ = worktree::release_worktree(paths, &session.project_id, lease_id);
                }
            }
        }
        if session_dir.exists() {
            fs::remove_dir_all(&session_dir).map_err(|e| {
                format!(
                    "failed to delete session directory {}: {e}",
                    session_dir.display()
                )
            })?;
        }
        Ok(true)
    }
}

fn validate_binding_key(key: &str) -> Result<(), String> {
    if let Some((eng, prof)) = key.split_once(':') {
        validate_safe_id(eng, "engine_key")?;
        validate_safe_id(prof, "profile_name")
    } else {
        validate_safe_id(key, "engine_key")
    }
}

fn generate_session_id(epoch_secs: u64) -> String {
    let seq = NEXT_SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    format!("sess-{epoch_secs}-{pid:x}-{seq:02x}")
}
