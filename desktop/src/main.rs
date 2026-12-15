#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! Aperture 极薄原生 Windows 桌面壳（Tauri v2 / WebView2）：
//! 进程内拉起 `127.0.0.1:0` 回环控制面并在窗口销毁或退出时确定性关停服务与全部 CLI 子进程树。

use std::env;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aperture_core::engine::switcher::StaticSwitcher;
use aperture_core::infra::git;
use aperture_core::infra::paths::AperturePaths;
use aperture_core::server::{RunningServer, ServerConfig, start_server};
use tauri::{Manager, RunEvent, WebviewUrl, WebviewWindowBuilder, WindowEvent, window::Color};

type ManagedServer = Arc<Mutex<Option<RunningServer>>>;

#[derive(Debug, Default, PartialEq, Eq)]
struct DesktopArgs {
    repo: Option<PathBuf>,
    home: Option<PathBuf>,
    headless_smoke: bool,
    show_help: bool,
}

impl DesktopArgs {
    fn parse(args: &[String]) -> Result<Self, String> {
        let (mut out, mut i) = (Self::default(), 0);
        while i < args.len() {
            match args[i].as_str() {
                "--repo" => {
                    i += 1;
                    out.repo = Some(PathBuf::from(args.get(i).ok_or("missing value for `--repo`")?));
                }
                "--home" => {
                    i += 1;
                    out.home = Some(PathBuf::from(args.get(i).ok_or("missing value for `--home`")?));
                }
                "--check" | "--headless-smoke" => out.headless_smoke = true,
                "--help" | "-h" => out.show_help = true,
                other => return Err(format!("unknown flag `{other}`")),
            }
            i += 1;
        }
        Ok(out)
    }
}

fn main() {
    if let Err(err) = try_main() {
        let _ = writeln!(std::io::stderr(), "[aperture-desktop] error: {err}");
        std::process::exit(1);
    }
}

fn try_main() -> Result<(), String> {
    let opts = DesktopArgs::parse(&env::args().skip(1).collect::<Vec<_>>())?;
    if opts.show_help {
        let _ = writeln!(std::io::stdout(), "Usage: aperture-desktop [--repo <path>] [--home <dir>] [--check|--headless-smoke]");
        return Ok(());
    }
    if let Some(home) = &opts.home {
        // SAFETY: 单线程启动入口设置环境变量，早于任何后台工作线程与 WebView2 线程创建。
        unsafe { env::set_var("APERTURE_HOME", home) };
    }
    let paths = opts.home.as_ref().map_or_else(AperturePaths::resolve, |h| Ok(AperturePaths::from_root(h)))?;
    let default_repo = resolve_default_repo(opts.repo.as_deref(), env::current_dir().ok().as_deref());
    if opts.headless_smoke {
        let addr = run_headless_smoke(paths, default_repo)?;
        let _ = writeln!(std::io::stdout(), "[aperture-desktop] headless-smoke ok: http://{addr}/api/status -> 200 OK");
        let _ = std::io::stdout().flush();
        return Ok(());
    }
    run_gui(start_loopback_server(paths, default_repo)?)
}

fn resolve_default_repo(explicit: Option<&Path>, cwd: Option<&Path>) -> Option<PathBuf> {
    explicit.map_or_else(
        || cwd.and_then(|dir| git::repo_root(dir).ok()),
        |repo| Some(git::repo_root(repo).unwrap_or_else(|_| repo.to_path_buf())),
    )
}

fn start_loopback_server(paths: AperturePaths, default_repo: Option<PathBuf>) -> Result<RunningServer, String> {
    let switcher = StaticSwitcher::load_or_default(&paths)?;
    let cfg = ServerConfig { bind_addr: "127.0.0.1:0".to_string(), allow_remote: false };
    start_server(paths, default_repo, switcher, cfg)
}

fn probe_status_endpoint(addr: SocketAddr) -> Result<String, String> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))
        .map_err(|e| format!("connect {addr} failed: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    stream
        .write_all(b"GET /api/status HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .map_err(|e| format!("send /api/status failed: {e}"))?;
    let mut raw = String::new();
    stream.read_to_string(&mut raw).map_err(|e| format!("read /api/status failed: {e}"))?;
    if !raw.starts_with("HTTP/1.1 200") || !raw.contains("\"app\":\"aperture\"") {
        return Err(format!("unexpected /api/status: {}", raw.lines().next().unwrap_or("<empty>")));
    }
    Ok(raw)
}

fn run_headless_smoke(paths: AperturePaths, default_repo: Option<PathBuf>) -> Result<SocketAddr, String> {
    let server = start_loopback_server(paths, default_repo)?;
    let (addr, res) = (server.local_addr(), probe_status_endpoint(server.local_addr()));
    server.shutdown();
    res.map(|_| addr)
}

fn take_and_shutdown(slot: &ManagedServer) {
    if let Ok(mut guard) = slot.lock() && let Some(server) = guard.take() {
        server.shutdown();
    }
}

fn run_gui(server: RunningServer) -> Result<(), String> {
    let url: tauri::Url = format!("http://{}/", server.local_addr())
        .parse()
        .map_err(|e| format!("invalid loopback URL: {e}"))?;
    let managed: ManagedServer = Arc::new(Mutex::new(Some(server)));
    let app = tauri::Builder::default()
        .manage(Arc::clone(&managed))
        .setup(move |app| {
            let mut win = WebviewWindowBuilder::new(app, "main", WebviewUrl::External(url))
                .title("Aperture — Multi-Engine Agent Workbench")
                .inner_size(1480.0, 920.0)
                .min_inner_size(1080.0, 680.0)
                .resizable(true)
                .background_color(Color(0x0B, 0x0C, 0x0E, 0xFF));
            if let Some(icon) = app.default_window_icon().cloned() {
                win = win.icon(icon)?;
            }
            win.build()?;
            Ok(())
        })
        .build(tauri::generate_context!())
        .map_err(|e| format!("failed to initialize Aperture desktop window: {e}"))?;

    app.run(|app_handle, event| match event {
        RunEvent::Exit => take_and_shutdown(&app_handle.state::<ManagedServer>()),
        RunEvent::WindowEvent { label, event: WindowEvent::Destroyed, .. } if label == "main" => {
            take_and_shutdown(&app_handle.state::<ManagedServer>());
        }
        _ => {}
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn parses_cli_flags_and_rejects_invalid_inputs() {
        let args: Vec<String> = ["--repo", r"D:\Repo", "--home", r"D:\Home", "--headless-smoke"]
            .into_iter().map(String::from).collect();
        let parsed = DesktopArgs::parse(&args).unwrap();
        assert_eq!((parsed.repo, parsed.home), (Some(PathBuf::from(r"D:\Repo")), Some(PathBuf::from(r"D:\Home"))));
        assert!(parsed.headless_smoke && DesktopArgs::parse(&["--check".to_string()]).unwrap().headless_smoke);
        assert!(DesktopArgs::parse(&["--repo".to_string()]).is_err());
        assert!(DesktopArgs::parse(&["--unknown".to_string()]).is_err());
    }

    #[test]
    fn default_repo_falls_back_to_cwd_only_inside_git_repository() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let non_git = env::temp_dir().join(format!("aperture-desktop-nongit-{nanos}"));
        fs::create_dir_all(&non_git).unwrap();
        assert_eq!(resolve_default_repo(None, Some(&non_git)), None);
        let _ = fs::remove_dir_all(&non_git);
        assert!(resolve_default_repo(None, Some(Path::new(env!("CARGO_MANIFEST_DIR")))).is_some());
    }

    #[test]
    fn loopback_server_smoke_and_managed_shutdown_are_deterministic() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let home = env::temp_dir().join(format!("aperture-desktop-smoke-{nanos}"));
        let paths = AperturePaths::from_root(&home);
        let addr = run_headless_smoke(paths.clone(), None).expect("headless smoke should pass");
        assert!(TcpStream::connect_timeout(&addr, Duration::from_millis(150)).is_err());

        let server = start_loopback_server(paths, None).unwrap();
        let (live_addr, managed) = (server.local_addr(), Arc::new(Mutex::new(Some(server))));
        assert!(probe_status_endpoint(live_addr).is_ok());
        take_and_shutdown(&managed);
        take_and_shutdown(&managed);
        assert!(TcpStream::connect_timeout(&live_addr, Duration::from_millis(150)).is_err());
        let _ = fs::remove_dir_all(&home);
    }
}
