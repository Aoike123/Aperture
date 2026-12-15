//! 零第三方依赖的本地 HTTP/1.1 + SSE 控制面与纯净暗房 Web 工作台入口。
//!
//! 默认仅绑定本机回环地址（`127.0.0.1:7700`），除非显式设置 `allow_remote = true`，
//! 通过 [`TurnCancelRegistry`] 管理会话成员并发轮次的进程树强杀句柄，
//! 并由 [`SseHub`] 向桌面 WebView2 或浏览器客户端实时推送归一化 `AgentEvent`、白板与红笔批注事件。

pub mod http;
pub mod routes;
pub mod routes_stage;
pub mod routes_studio;
pub mod ui;

use std::collections::BTreeMap;
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::json;

use crate::collab::BoardPost;
use crate::engine::event::AgentEvent;
use crate::engine::switcher::StaticSwitcher;
use crate::infra::paths::AperturePaths;
use crate::infra::process::CancelHandle;
use crate::session::Session;

/// 本地 HTTP + SSE 控制面启动参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerConfig {
    pub bind_addr: String,
    pub allow_remote: bool,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind_addr: "127.0.0.1:7700".to_string(),
            allow_remote: false,
        }
    }
}

/// 按 `(session_id, member_name)` 追踪活跃轮次与进程树取消句柄的并发注册表。
#[derive(Clone, Default)]
pub struct TurnCancelRegistry {
    handles: Arc<Mutex<BTreeMap<(String, String), CancelHandle>>>,
    active_flags: Arc<Mutex<BTreeMap<(String, String), Arc<AtomicBool>>>>,
}

/// 单个 `(session_id, member_name)` 活跃轮次的 RAII 生命周期守卫；析构时自动清理注册表。
pub struct TurnGuard {
    registry: TurnCancelRegistry,
    key: (String, String),
}

impl Drop for TurnGuard {
    fn drop(&mut self) {
        if let Ok(mut handles) = self.registry.handles.lock() {
            handles.remove(&self.key);
        }
        if let Ok(mut active) = self.registry.active_flags.lock() {
            active.remove(&self.key);
        }
    }
}

impl TurnCancelRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// 暴露底层 `(session_id, member_name) -> CancelHandle` 映射表。
    pub fn handles(&self) -> &Arc<Mutex<BTreeMap<(String, String), CancelHandle>>> {
        &self.handles
    }

    /// 原子抢占某个会话成员的轮次执行权；若该成员已有运行中轮次则返回 `None`（对应 `409 Conflict`）。
    pub fn try_begin_turn(&self, session_id: &str, member_name: &str) -> Option<TurnGuard> {
        let key = (session_id.to_string(), member_name.to_string());
        let mut active = self.active_flags.lock().ok()?;
        if active.contains_key(&key) {
            return None;
        }
        active.insert(key.clone(), Arc::new(AtomicBool::new(false)));
        drop(active);
        Some(TurnGuard {
            registry: self.clone(),
            key,
        })
    }

    /// 子进程拉起瞬间登记 `CancelHandle`；若抢占后、拉起前已收到取消请求则立即终止进程树。
    pub fn register_handle(&self, session_id: &str, member_name: &str, handle: CancelHandle) {
        let key = (session_id.to_string(), member_name.to_string());
        let already_cancelled = self
            .active_flags
            .lock()
            .ok()
            .and_then(|map| map.get(&key).cloned())
            .is_some_and(|flag| flag.load(Ordering::SeqCst));
        if already_cancelled {
            handle.cancel();
        }
        if let Ok(mut handles) = self.handles.lock() {
            handles.insert(key, handle);
        }
    }

    /// 取消指定会话下的单个成员（或 `member == None` 时该会话全部活跃成员），返回触发取消的成员数。
    pub fn cancel(&self, session_id: &str, member: Option<&str>) -> usize {
        let mut targets = Vec::new();
        if let Ok(active) = self.active_flags.lock() {
            for ((sid, m), flag) in active.iter() {
                if sid == session_id && member.is_none_or(|target| target == m) {
                    flag.store(true, Ordering::SeqCst);
                    targets.push((sid.clone(), m.clone()));
                }
            }
        }
        let handles_to_cancel: Vec<CancelHandle> = if let Ok(handles) = self.handles.lock() {
            targets
                .iter()
                .filter_map(|k| handles.get(k).cloned())
                .collect()
        } else {
            Vec::new()
        };
        for handle in handles_to_cancel {
            handle.cancel();
        }
        targets.len()
    }

    /// 取消当前服务器上所有活跃轮次（桌面窗口关闭或守护进程停机时确保零孤儿子进程树）。
    pub fn cancel_all(&self) -> usize {
        let mut active_count = 0;
        if let Ok(active) = self.active_flags.lock() {
            active_count = active.len();
            for flag in active.values() {
                flag.store(true, Ordering::SeqCst);
            }
        }
        let all_handles: Vec<CancelHandle> = self
            .handles
            .lock()
            .map(|h| h.values().cloned().collect())
            .unwrap_or_default();
        let handle_count = all_handles.len();
        for handle in all_handles {
            handle.cancel();
        }
        active_count.max(handle_count)
    }

    /// 返回指定会话当前正在执行轮次的成员名有序列表。
    pub fn active_members(&self, session_id: &str) -> Vec<String> {
        let Ok(active) = self.active_flags.lock() else {
            return Vec::new();
        };
        active
            .keys()
            .filter(|(sid, _)| sid == session_id)
            .map(|(_, member)| member.clone())
            .collect()
    }
}

/// 按 `session_id` 多播实时 JSON 事件的轻量 SSE 通道中心；断开或停机时自动回收失效发送端。
#[derive(Clone, Default)]
pub struct SseHub {
    subscribers: Arc<Mutex<Vec<(String, mpsc::Sender<String>)>>>,
}

impl SseHub {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn subscribers(&self) -> &Arc<Mutex<Vec<(String, mpsc::Sender<String>)>>> {
        &self.subscribers
    }

    /// 为指定 `session_id` 注册一条新的 SSE 事件接收通道。
    pub fn subscribe(&self, session_id: impl Into<String>) -> mpsc::Receiver<String> {
        let (tx, rx) = mpsc::channel();
        if let Ok(mut subs) = self.subscribers.lock() {
            subs.push((session_id.into(), tx));
        }
        rx
    }

    /// 向订阅了 `session_id` 的所有活跃客户端广播单行 JSON 文本，自动剔除已断开的接收端。
    pub fn broadcast_value(&self, session_id: &str, payload: &serde_json::Value) {
        let Ok(serialized) = serde_json::to_string(payload) else {
            return;
        };
        if let Ok(mut subs) = self.subscribers.lock() {
            subs.retain(|(sub_sid, tx)| {
                if sub_sid == session_id {
                    tx.send(serialized.clone()).is_ok()
                } else {
                    true
                }
            });
        }
    }

    /// 广播某个成员产生的实时 `AgentEvent`。
    pub fn broadcast_agent_event(&self, session_id: &str, member: &str, event: &AgentEvent) {
        let payload = json!({
            "kind": "agent_event",
            "session_id": session_id,
            "member": member,
            "event": event,
        });
        self.broadcast_value(session_id, &payload);
    }

    /// 广播新追加的 `#seq` 共享白板消息。
    pub fn broadcast_board_post(&self, session_id: &str, post: &BoardPost) {
        let payload = json!({
            "kind": "board_post",
            "session_id": session_id,
            "member": post.author,
            "post": post,
            "event": { "type": "board_post", "post": post },
        });
        self.broadcast_value(session_id, &payload);
    }

    /// 关闭并清空所有 SSE 发送通道，唤醒所有阻塞在 `GET /api/sessions/<id>/events` 的工作线程退出。
    pub fn close_all(&self) {
        if let Ok(mut subs) = self.subscribers.lock() {
            subs.clear();
        }
    }
}

/// 跨请求线程共享的控制面运行态上下文（支持 `PUT /api/config` 在线热重载 `StaticSwitcher`）。
pub(crate) struct ServerState {
    pub paths: AperturePaths,
    pub default_repo: Option<PathBuf>,
    switcher: RwLock<StaticSwitcher>,
    pub cancel_registry: TurnCancelRegistry,
    pub sse_hub: SseHub,
    pub shutting_down: Arc<AtomicBool>,
    pub session_io_lock: Mutex<()>,
    known_sessions: Mutex<BTreeMap<String, Session>>,
}

impl ServerState {
    fn new(
        paths: AperturePaths,
        default_repo: Option<PathBuf>,
        switcher: StaticSwitcher,
    ) -> Arc<Self> {
        Arc::new(Self {
            paths,
            default_repo,
            switcher: RwLock::new(switcher),
            cancel_registry: TurnCancelRegistry::new(),
            sse_hub: SseHub::new(),
            shutting_down: Arc::new(AtomicBool::new(false)),
            session_io_lock: Mutex::new(()),
            known_sessions: Mutex::new(BTreeMap::new()),
        })
    }

    /// 获取当前生效的槽位切换者快照。
    pub fn current_switcher(&self) -> Result<StaticSwitcher, String> {
        self.switcher
            .read()
            .map(|guard| guard.clone())
            .map_err(|_| "switcher RwLock poisoned".to_string())
    }

    /// 在线热替换全局槽位切换者（无需重启桌面应用或断开活跃 SSE 连接）。
    pub fn replace_switcher(&self, next: StaticSwitcher) -> Result<(), String> {
        let mut guard = self
            .switcher
            .write()
            .map_err(|_| "switcher RwLock poisoned".to_string())?;
        *guard = next;
        Ok(())
    }

    /// 读取会话权威状态：无并发轮次时优先以磁盘为准，有并发轮次时合并内存新增成员与兄弟绑定。
    pub fn load_authoritative_session(&self, session_id: &str) -> Result<Session, String> {
        let disk = Session::load(&self.paths, session_id)?;
        let mut cache = self
            .known_sessions
            .lock()
            .map_err(|_| "session cache poisoned".to_string())?;
        if self.cancel_registry.active_members(session_id).is_empty() {
            cache.insert(session_id.to_string(), disk.clone());
            return Ok(disk);
        }
        if let Some(cached) = cache.get(session_id) {
            return Ok(cached.clone());
        }
        cache.insert(session_id.to_string(), disk.clone());
        Ok(disk)
    }

    /// 持久化会话权威快照（用于新建会话、添加/移除成员、合入释放租约等同步变更）。
    pub fn record_authoritative_session(&self, session: &Session) {
        if let Ok(mut cache) = self.known_sessions.lock() {
            cache.insert(session.session_id.clone(), session.clone());
        }
    }

    /// 会话删除后同步清除内存权威缓存。
    pub fn purge_cached_session(&self, session_id: &str) {
        if let Ok(mut cache) = self.known_sessions.lock() {
            cache.remove(session_id);
        }
    }

    /// 单成员后台轮次结束后，仅将该成员更新后的槽位绑定合并回权威会话，防止覆盖并发新增或移除的兄弟成员。
    pub fn reconcile_member_turn(&self, finished_session: &Session, member_name: &str) {
        let _guard = self.session_io_lock.lock().ok();
        let Some(updated_member) = finished_session.member(member_name).cloned() else {
            return;
        };
        let mut base = self
            .known_sessions
            .lock()
            .ok()
            .and_then(|c| c.get(&finished_session.session_id).cloned())
            .or_else(|| Session::load(&self.paths, &finished_session.session_id).ok())
            .unwrap_or_else(|| finished_session.clone());
        if let Some(slot) = base.member_mut(member_name) {
            *slot = updated_member;
            let _ = base.save(&self.paths);
            self.record_authoritative_session(&base);
        }
    }
}

/// 后台运行中的本地控制面实例句柄。
pub struct RunningServer {
    local_addr: SocketAddr,
    state: Arc<ServerState>,
    accept_thread: Mutex<Option<JoinHandle<()>>>,
}

impl RunningServer {
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// 触发确定性优雅停机：设置停止标志、强杀全部活跃 CLI 进程树、关闭 SSE 流并唤醒监听套接字退出。
    pub fn shutdown(&self) {
        if !self.state.shutting_down.swap(true, Ordering::SeqCst) {
            self.state.cancel_registry.cancel_all();
            self.state.sse_hub.close_all();
            let wake_addr = wakeup_connect_addr(self.local_addr);
            let _ = TcpStream::connect_timeout(&wake_addr, Duration::from_millis(200));
        }
        if let Ok(mut slot) = self.accept_thread.lock() {
            if let Some(handle) = slot.take() {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 在后台线程启动 HTTP + SSE 服务并返回绑定地址与停机控制句柄（支持 `127.0.0.1:0` 随机端口）。
pub fn start_server(
    paths: AperturePaths,
    default_repo: Option<PathBuf>,
    switcher: StaticSwitcher,
    cfg: ServerConfig,
) -> Result<RunningServer, String> {
    let (listener, local_addr) = bind_validated_listener(&cfg)?;
    let state = ServerState::new(paths, default_repo, switcher);
    let loop_state = Arc::clone(&state);

    let handle = thread::Builder::new()
        .name("aperture-http-accept".to_string())
        .spawn(move || run_accept_loop(listener, loop_state))
        .map_err(|e| format!("failed to spawn HTTP accept thread: {e}"))?;

    Ok(RunningServer {
        local_addr,
        state,
        accept_thread: Mutex::new(Some(handle)),
    })
}

/// 在当前线程阻塞运行本地 HTTP + SSE 控制面（供 `aperture serve` 命令直接调用）。
pub fn serve_blocking(
    paths: AperturePaths,
    default_repo: Option<PathBuf>,
    switcher: StaticSwitcher,
    cfg: ServerConfig,
) -> Result<(), String> {
    let (listener, local_addr) = bind_validated_listener(&cfg)?;
    let state = ServerState::new(paths, default_repo, switcher);
    eprintln!("[aperture] workbench server listening on http://{local_addr}");
    run_accept_loop(listener, state);
    Ok(())
}

fn bind_validated_listener(cfg: &ServerConfig) -> Result<(TcpListener, SocketAddr), String> {
    let trimmed = cfg.bind_addr.trim();
    if trimmed.is_empty() {
        return Err("server bind address cannot be empty".to_string());
    }
    let mut resolved: Vec<SocketAddr> = trimmed
        .to_socket_addrs()
        .map_err(|e| format!("invalid bind address `{trimmed}`: {e}"))?
        .collect();
    if resolved.is_empty() {
        return Err(format!("bind address `{trimmed}` resolved to no socket addresses"));
    }
    if !cfg.allow_remote && resolved.iter().any(|addr| !addr.ip().is_loopback()) {
        return Err(format!(
            "refusing non-loopback bind `{trimmed}` without explicit allow_remote=true"
        ));
    }

    resolved.sort_by_key(|addr| if addr.is_ipv4() { 0 } else { 1 });

    let mut last_err = None;
    for candidate in resolved {
        match TcpListener::bind(candidate) {
            Ok(listener) => {
                let local_addr = listener
                    .local_addr()
                    .map_err(|e| format!("failed to query bound local_addr: {e}"))?;
                if !cfg.allow_remote && !local_addr.ip().is_loopback() {
                    return Err(format!(
                        "refusing non-loopback socket `{local_addr}` without allow_remote=true"
                    ));
                }
                return Ok((listener, local_addr));
            }
            Err(e) => last_err = Some(e),
        }
    }
    Err(format!(
        "failed to bind `{trimmed}`: {}",
        last_err.map(|e| e.to_string()).unwrap_or_else(|| "unknown error".to_string())
    ))
}

fn wakeup_connect_addr(bound: SocketAddr) -> SocketAddr {
    if bound.ip().is_unspecified() {
        if bound.is_ipv4() {
            SocketAddr::from(([127, 0, 0, 1], bound.port()))
        } else {
            SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], bound.port()))
        }
    } else {
        bound
    }
}

fn run_accept_loop(listener: TcpListener, state: Arc<ServerState>) {
    loop {
        if state.shutting_down.load(Ordering::SeqCst) {
            break;
        }
        match listener.accept() {
            Ok((stream, _peer)) => {
                if state.shutting_down.load(Ordering::SeqCst) {
                    break;
                }
                let conn_state = Arc::clone(&state);
                let _ = thread::Builder::new()
                    .name("aperture-http-conn".to_string())
                    .spawn(move || routes::handle_connection(stream, conn_state));
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => {
                if state.shutting_down.load(Ordering::SeqCst) {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_loopback_bind_unless_allow_remote_is_set() {
        let denied = ServerConfig {
            bind_addr: "0.0.0.0:7700".to_string(),
            allow_remote: false,
        };
        let err = bind_validated_listener(&denied).unwrap_err();
        assert!(err.contains("non-loopback"));

        let loopback = ServerConfig {
            bind_addr: "127.0.0.1:0".to_string(),
            allow_remote: false,
        };
        let (_listener, addr) = bind_validated_listener(&loopback).unwrap();
        assert!(addr.ip().is_loopback());
        assert_ne!(addr.port(), 0);
    }
}
