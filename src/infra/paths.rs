//! 电脑级 `~/.aperture/` 目录规则、Windows 路径规整与安全 ID 校验。

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static NEXT_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// 剥离 Windows 扩展路径前缀（`\\?\` 与 `\\?\UNC\`），
/// 避免 `git` 或 `cmd /C mklink /J` 处理长路径前缀时出错。
pub fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{unc}"));
    }
    if let Some(local) = raw.strip_prefix(r"\\?\") {
        return PathBuf::from(local);
    }
    path.to_path_buf()
}

/// 若路径已在磁盘存在则规范化为真实路径，并去掉 Windows `\\?\` 前缀。
pub fn normalize_path(path: &Path) -> PathBuf {
    match fs::canonicalize(path) {
        Ok(canon) => strip_verbatim_prefix(&canon),
        Err(_) => strip_verbatim_prefix(path),
    }
}

/// 根据仓库根目录路径计算稳定的项目标识 `{仓库名缩写}-{8位哈希}`。
/// 全程纯内存计算，绝不在业务代码仓库内生成隐藏文件。
pub fn compute_project_id(project_root: &Path) -> String {
    let normalized = normalize_path(project_root);
    let mut key = normalized.to_string_lossy().replace('\\', "/");
    while key.len() > 1 && key.ends_with('/') {
        // 保留 Windows 盘符根目录的斜杠（例如 `D:/`）。
        if key.len() == 3 && key.as_bytes()[1] == b':' {
            break;
        }
        key.pop();
    }
    if cfg!(windows) {
        // Windows 路径大小写不敏感，统一转小写以保证哈希稳定。
        key = key.to_ascii_lowercase();
    }

    let hash32 = (fnv1a64(key.as_bytes()) & 0xffff_ffff) as u32;
    let base = normalized
        .file_name()
        .map(|s| s.to_string_lossy())
        .unwrap_or_default();
    let slug = sanitize_slug(&base);
    format!("{slug}-{hash32:08x}")
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn sanitize_slug(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            out.push(lower);
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 24 {
            break;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "repo".to_string()
    } else {
        out
    }
}

/// 校验用于文件名和 TOML 分段键的标识符，防止路径穿越（如 `../`）或非法字符。
pub fn validate_safe_id(id: &str, label: &str) -> Result<(), String> {
    if id.is_empty() {
        return Err(format!("{label} cannot be empty"));
    }
    if id.len() > 64 {
        return Err(format!("{label} `{id}` exceeds 64 characters"));
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(format!(
            "{label} `{id}` may only contain ASCII letters, digits, `-`, and `_`"
        ));
    }
    Ok(())
}

/// 校验相对子路径，拒绝绝对路径、盘符前缀及 `..` 越界跳转。
pub fn validate_relative_subpath(rel: &str) -> Result<PathBuf, String> {
    let trimmed = rel.trim();
    if trimmed.is_empty() {
        return Err("relative subpath cannot be empty".to_string());
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return Err(format!("subpath `{rel}` must be relative"));
    }
    if trimmed.as_bytes().get(1) == Some(&b':') {
        return Err(format!("subpath `{rel}` must not include a drive letter"));
    }

    let mut clean = PathBuf::new();
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("subpath `{rel}` escapes workspace boundary"));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(format!("subpath `{rel}` resolves to empty path"));
    }
    Ok(clean)
}

/// 将 UTF-8 文本写入目标文件（自动先创建缺失的父目录）。
pub fn write_text_file(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create directory {}: {e}", parent.display()))?;
    }
    fs::write(path, content)
        .map_err(|e| format!("failed to write {}: {e}", path.display()))
}

/// 将 UTF-8 文本原子写入目标文件：先写同目录临时文件再重命名替换，防止半写损坏原生会话。
pub fn atomic_write_text_file(path: &Path, content: &str) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|e| format!("failed to create directory {}: {e}", parent.display()))?;

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let seq = NEXT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("tmp");
    let tmp_path = parent.join(format!(".{file_name}.tmp-{pid}-{nanos}-{seq}"));

    if let Err(e) = fs::write(&tmp_path, content) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("failed to write temp file {}: {e}", tmp_path.display()));
    }

    if let Err(rename_err) = fs::rename(&tmp_path, path) {
        if path.exists() {
            let _ = fs::remove_file(path);
            if let Err(retry_err) = fs::rename(&tmp_path, path) {
                let _ = fs::remove_file(&tmp_path);
                return Err(format!("failed to replace {}: {retry_err}", path.display()));
            }
        } else {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!(
                "failed to move temp file to {}: {rename_err}",
                path.display()
            ));
        }
    }
    Ok(())
}

/// 解析当前用户的主目录（优先 `USERPROFILE`，其次 `HOME`）。
pub fn user_home_dir() -> Result<PathBuf, String> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .filter(|v| !v.is_empty())
        .map(|home| strip_verbatim_prefix(&PathBuf::from(home)))
        .ok_or_else(|| "cannot resolve user home directory (USERPROFILE/HOME unset)".to_string())
}

/// 返回本机默认 Codex 状态目录（`<home>/.codex`）。
pub fn default_codex_home_dir() -> Result<PathBuf, String> {
    Ok(user_home_dir()?.join(".codex"))
}

/// 返回本机默认 Claude Code 配置与会话目录（`<home>/.claude`）。
pub fn default_claude_config_dir() -> Result<PathBuf, String> {
    Ok(user_home_dir()?.join(".claude"))
}

/// 返回本机 Antigravity CLI 官方插件目录：
/// 优先读取 `APERTURE_AGY_PLUGINS_DIR`（便于离线测试隔离），否则使用 `<home>/.gemini/config/plugins`。
pub fn default_agy_plugins_dir() -> Result<PathBuf, String> {
    if let Ok(custom) = std::env::var("APERTURE_AGY_PLUGINS_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return Ok(strip_verbatim_prefix(Path::new(trimmed)));
        }
    }
    Ok(user_home_dir()?.join(".gemini").join("config").join("plugins"))
}

/// 获取当前 UNIX 时间戳（单位：秒）。
pub fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 统一管理电脑级 `~/.aperture/` 运行态目录结构。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AperturePaths {
    root: PathBuf,
}

impl AperturePaths {
    /// 解析根目录：优先读取 `APERTURE_HOME` 环境变量，否则回落到 `<USERPROFILE|HOME>/.aperture`。
    pub fn resolve() -> Result<Self, String> {
        if let Ok(custom) = std::env::var("APERTURE_HOME") {
            let trimmed = custom.trim();
            if !trimmed.is_empty() {
                return Ok(Self::from_root(strip_verbatim_prefix(Path::new(trimmed))));
            }
        }
        Ok(Self::from_root(user_home_dir()?.join(".aperture")))
    }

    pub fn from_root(root: impl Into<PathBuf>) -> Self {
        Self {
            root: strip_verbatim_prefix(&root.into()),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn config_file(&self) -> PathBuf {
        self.root.join("config.toml")
    }

    pub fn workspaces_dir(&self) -> PathBuf {
        self.root.join("workspaces")
    }

    pub fn workspace_file(&self, project_id: &str) -> PathBuf {
        self.workspaces_dir().join(format!("{project_id}.toml"))
    }

    pub fn worktrees_root(&self) -> PathBuf {
        self.root.join("worktrees")
    }

    pub fn worktrees_dir(&self, project_id: &str) -> PathBuf {
        self.worktrees_root().join(project_id)
    }

    pub fn worktree_dir(&self, project_id: &str, lease_id: &str) -> PathBuf {
        self.worktrees_dir(project_id).join(lease_id)
    }

    /// Worktree 租约元数据文件（存放在 worktree 目录外侧，防止污染工作树内容）。
    pub fn worktree_meta_file(&self, project_id: &str, lease_id: &str) -> PathBuf {
        self.worktrees_dir(project_id).join(format!("{lease_id}.toml"))
    }

    pub fn sessions_dir(&self) -> PathBuf {
        self.root.join("sessions")
    }

    pub fn session_dir(&self, session_id: &str) -> PathBuf {
        self.sessions_dir().join(session_id)
    }

    pub fn session_file(&self, session_id: &str) -> PathBuf {
        self.session_dir(session_id).join("session.toml")
    }

    /// 会话级共享白板路径（预留给未来多成员协作，当前 M1 单人场景绝不主动生成或暴露）。
    pub fn session_board_file(&self, session_id: &str) -> PathBuf {
        self.session_dir(session_id).join("board.jsonl")
    }

    /// 会话级纯净可见对话账本路径（`sessions/<session_id>/transcript.jsonl`），只记录用户原话与可见答复。
    pub fn session_transcript_file(&self, session_id: &str) -> PathBuf {
        self.session_dir(session_id).join("transcript.jsonl")
    }

    /// 会话级运行轨迹看板日志路径（`sessions/<session_id>/trace.jsonl`），支持通过配置或参数零开销关闭。
    pub fn session_trace_file(&self, session_id: &str) -> PathBuf {
        self.session_dir(session_id).join("trace.jsonl")
    }

    /// 某个引擎在当前任务会话下存放原生续聊文件的目录（`sessions/<session_id>/native/<引擎>/`）。
    pub fn session_native_engine_dir(&self, session_id: &str, engine: &str) -> PathBuf {
        self.session_dir(session_id).join("native").join(engine)
    }

    /// 供 Pi `--append-system-prompt` 挂载的纯净跨槽位上下文文件。
    pub fn session_native_context_file(
        &self,
        session_id: &str,
        engine: &str,
        member: &str,
    ) -> PathBuf {
        self.session_native_engine_dir(session_id, engine)
            .join(format!("context-{member}.md"))
    }

    /// 供 Agy `PreInvocation` 官方钩子消费的一次性摘要载荷路径。
    pub fn session_native_agy_hook_file(
        &self,
        session_id: &str,
        member: &str,
        turn_id: &str,
    ) -> PathBuf {
        self.session_native_engine_dir(session_id, "agy")
            .join(format!("hook-{member}-{turn_id}.json"))
    }

    pub fn accounts_dir(&self) -> PathBuf {
        self.root.join("accounts")
    }

    /// 各引擎与账号档案的独立隔离 HOME 目录（`accounts/<引擎>/<档案>/`）。
    pub fn engine_home_dir(&self, engine: &str, profile: &str) -> PathBuf {
        self.accounts_dir().join(engine).join(profile)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_windows_verbatim_prefixes() {
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\D:\Code\Aperture")),
            PathBuf::from(r"D:\Code\Aperture")
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\UNC\server\share\repo")),
            PathBuf::from(r"\\server\share\repo")
        );
    }

    #[test]
    fn validates_safe_ids_and_subpaths() {
        assert!(validate_safe_id("worker-a_1", "member").is_ok());
        assert!(validate_safe_id("", "member").is_err());
        assert!(validate_safe_id("../escape", "member").is_err());
        assert!(validate_safe_id("a.b", "member").is_err());

        assert_eq!(
            validate_relative_subpath("node_modules/.cache").unwrap(),
            PathBuf::from("node_modules/.cache")
        );
        assert!(validate_relative_subpath("../outside").is_err());
        assert!(validate_relative_subpath(r"C:\Windows").is_err());
        assert!(validate_relative_subpath("/etc/passwd").is_err());
    }

    #[test]
    fn project_id_is_deterministic_and_readable() {
        let a = compute_project_id(Path::new(r"D:\Code\Agent\Aperture"));
        let b = compute_project_id(Path::new(r"D:\Code\Agent\Aperture\"));
        assert_eq!(a, b);
        assert!(a.starts_with("aperture-"));
        assert_eq!(a.len(), "aperture-".len() + 8);
    }

    #[test]
    fn atomic_write_overwrites_cleanly_and_exposes_agy_hook_path() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("aperture-paths-atomic-{nanos}"));
        let file = root.join("nested/session.jsonl");

        atomic_write_text_file(&file, "line1\n").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "line1\n");

        atomic_write_text_file(&file, "line1\nline2\n").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "line1\nline2\n");

        let paths = AperturePaths::from_root(&root);
        let hook_path = paths.session_native_agy_hook_file("s1", "main", "turn-1");
        assert!(hook_path.ends_with(Path::new("sessions/s1/native/agy/hook-main-turn-1.json")));

        let _ = fs::remove_dir_all(&root);
    }
}
