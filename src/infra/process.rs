//! 跨平台子进程树托管器：
//! - Windows 使用 Job Object（`KILL_ON_JOB_CLOSE`），彻底覆盖 `.cmd -> node -> 子进程` 多级链条，强杀后零孤儿进程。
//! - Unix 使用独立进程组（`setpgid` + `kill(-pgid, SIGKILL)`）。

use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// 在 Windows 下为子进程命令附加 `CREATE_NO_WINDOW`（`0x0800_0000`），彻底消除控制台黑框闪烁。
pub fn apply_no_window(cmd: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// 构造默认无控制台窗口闪烁的子进程 [`Command`]。
pub fn headless_command<S: AsRef<std::ffi::OsStr>>(program: S) -> Command {
    let mut cmd = Command::new(program);
    apply_no_window(&mut cmd);
    cmd
}

/// 可跨线程安全触发的取消句柄（用于超时、Ctrl+C 或程序主动中止子进程树）。
#[derive(Clone)]
pub struct CancelHandle {
    cancelled: Arc<AtomicBool>,
    #[cfg(windows)]
    job: Arc<win32::JobInner>,
    #[cfg(not(windows))]
    pgid: i32,
}

impl CancelHandle {
    /// 立即终止受托管的整棵子进程树。
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        #[cfg(windows)]
        self.job.terminate();
        #[cfg(not(windows))]
        unix::kill_process_group(self.pgid);
    }

    /// 返回是否已被触发过取消。
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// 受进程树边界保护的活跃子进程句柄。
pub struct ManagedChild {
    child: Child,
    cancelled: Arc<AtomicBool>,
    #[cfg(windows)]
    job: Arc<win32::JobInner>,
    #[cfg(not(windows))]
    pgid: i32,
}

impl ManagedChild {
    /// 拉起子进程并将其纳入进程树托管边界（Windows Job Object / Unix 进程组）。
    pub fn spawn(cmd: &mut Command) -> Result<Self, String> {
        apply_no_window(cmd);
        let cancelled = Arc::new(AtomicBool::new(false));

        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;

            let job = win32::JobInner::create_kill_on_close()?;
            let mut child = cmd
                .spawn()
                .map_err(|e| format!("failed to spawn process: {e}"))?;

            if let Err(assign_err) = job.assign_process(child.as_raw_handle()) {
                // 若子进程启动极快已自行退出，则无需报错；否则立即强杀避免逃逸。
                match child.try_wait() {
                    Ok(Some(_)) => {}
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(assign_err);
                    }
                }
            }

            Ok(Self {
                child,
                cancelled,
                job: Arc::new(job),
            })
        }

        #[cfg(not(windows))]
        {
            unix::configure_process_group(cmd);
            let child = cmd
                .spawn()
                .map_err(|e| format!("failed to spawn process: {e}"))?;
            let pgid = child.id() as i32;
            Ok(Self {
                child,
                cancelled,
                pgid,
            })
        }
    }

    pub fn id(&self) -> u32 {
        self.child.id()
    }

    pub fn cancel_handle(&self) -> CancelHandle {
        CancelHandle {
            cancelled: Arc::clone(&self.cancelled),
            #[cfg(windows)]
            job: Arc::clone(&self.job),
            #[cfg(not(windows))]
            pgid: self.pgid,
        }
    }

    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin.take()
    }

    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr.take()
    }

    pub fn wait(&mut self) -> Result<ExitStatus, String> {
        self.child
            .wait()
            .map_err(|e| format!("failed waiting for child process: {e}"))
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        // 析构时主动关闭 Job 句柄：由于已设置 KILL_ON_JOB_CLOSE，
        // 即使还有后代进程残留也会被操作系统瞬间连根清除。
        #[cfg(windows)]
        self.job.close_now();
    }
}

/// 查询指定操作系统 PID 当前是否仍然存活。
pub fn is_process_alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        win32::is_pid_alive(pid)
    }
    #[cfg(not(windows))]
    {
        unix::is_pid_alive(pid)
    }
}

static ACTIVE_CTRLC_CANCEL: Mutex<Option<CancelHandle>> = Mutex::new(None);

/// 将当前活跃子进程的取消句柄绑定到控制台 `Ctrl+C` 事件上。
pub fn install_ctrlc_cancel(handle: CancelHandle) {
    if let Ok(mut guard) = ACTIVE_CTRLC_CANCEL.lock() {
        *guard = Some(handle);
    }
    #[cfg(windows)]
    win32::ensure_ctrlc_handler_installed();
}

/// 清除当前绑定的 `Ctrl+C` 取消句柄。
pub fn clear_ctrlc_cancel() {
    if let Ok(mut guard) = ACTIVE_CTRLC_CANCEL.lock() {
        *guard = None;
    }
}

#[cfg(windows)]
mod win32 {
    use super::ACTIVE_CTRLC_CANCEL;
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    pub type Handle = *mut c_void;

    const JOB_OBJECT_EXTENDED_LIMIT_INFO_CLASS: u32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    const CTRL_C_EVENT: u32 = 0;
    const CTRL_BREAK_EVENT: u32 = 1;
    const CTRL_CLOSE_EVENT: u32 = 2;

    static HANDLER_INSTALLED: AtomicBool = AtomicBool::new(false);

    #[repr(C)]
    #[derive(Default)]
    pub struct JobObjectBasicLimitInformation {
        pub per_process_user_time_limit: i64,
        pub per_job_user_time_limit: i64,
        pub limit_flags: u32,
        pub minimum_working_set_size: usize,
        pub maximum_working_set_size: usize,
        pub active_process_limit: u32,
        pub affinity: usize,
        pub priority_class: u32,
        pub scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    pub struct IoCounters {
        pub read_operation_count: u64,
        pub write_operation_count: u64,
        pub other_operation_count: u64,
        pub read_transfer_count: u64,
        pub write_transfer_count: u64,
        pub other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    pub struct JobObjectExtendedLimitInformation {
        pub basic_limit_information: JobObjectBasicLimitInformation,
        pub io_info: IoCounters,
        pub process_memory_limit: usize,
        pub job_memory_limit: usize,
        pub peak_process_memory_used: usize,
        pub peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(security_attributes: *mut c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(
            job: Handle,
            info_class: u32,
            info: *const c_void,
            info_length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        fn TerminateJobObject(job: Handle, exit_code: u32) -> i32;
        fn CloseHandle(object: Handle) -> i32;
        fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> Handle;
        fn GetExitCodeProcess(process: Handle, exit_code: *mut u32) -> i32;
        fn GetLastError() -> u32;
        fn SetConsoleCtrlHandler(
            handler_routine: Option<unsafe extern "system" fn(u32) -> i32>,
            add: i32,
        ) -> i32;
    }

    pub struct JobInner {
        handle: Mutex<Option<Handle>>,
    }

    // 安全性说明：Win32 Job Object 句柄跨线程可安全用于 TerminateJobObject / CloseHandle，
    // 且所有访问均由内部 Mutex 串行化，绝不会发生重复关闭或悬空句柄访问。
    unsafe impl Send for JobInner {}
    unsafe impl Sync for JobInner {}

    impl JobInner {
        pub fn create_kill_on_close() -> Result<Self, String> {
            let job = unsafe { CreateJobObjectW(ptr::null_mut(), ptr::null()) };
            if job.is_null() {
                let err = unsafe { GetLastError() };
                return Err(format!("CreateJobObjectW failed (win32 error {err})"));
            }

            let mut info = JobObjectExtendedLimitInformation::default();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

            let ok = unsafe {
                SetInformationJobObject(
                    job,
                    JOB_OBJECT_EXTENDED_LIMIT_INFO_CLASS,
                    (&raw const info).cast(),
                    std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
                )
            };
            if ok == 0 {
                let err = unsafe { GetLastError() };
                unsafe { CloseHandle(job) };
                return Err(format!(
                    "SetInformationJobObject(KILL_ON_JOB_CLOSE) failed (win32 error {err})"
                ));
            }

            Ok(Self {
                handle: Mutex::new(Some(job)),
            })
        }

        pub fn assign_process(&self, process_handle: Handle) -> Result<(), String> {
            let guard = self
                .handle
                .lock()
                .map_err(|_| "job mutex poisoned".to_string())?;
            let Some(job) = *guard else {
                return Err("job object already closed".to_string());
            };
            let ok = unsafe { AssignProcessToJobObject(job, process_handle) };
            if ok == 0 {
                let err = unsafe { GetLastError() };
                return Err(format!(
                    "AssignProcessToJobObject failed (win32 error {err})"
                ));
            }
            Ok(())
        }

        pub fn terminate(&self) {
            if let Ok(guard) = self.handle.lock() {
                if let Some(job) = *guard {
                    unsafe {
                        TerminateJobObject(job, 1);
                    }
                }
            }
        }

        pub fn close_now(&self) {
            if let Ok(mut guard) = self.handle.lock() {
                if let Some(job) = guard.take() {
                    unsafe {
                        CloseHandle(job);
                    }
                }
            }
        }
    }

    impl Drop for JobInner {
        fn drop(&mut self) {
            self.close_now();
        }
    }

    pub fn is_pid_alive(pid: u32) -> bool {
        let proc_handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if proc_handle.is_null() {
            return false;
        }
        let mut exit_code: u32 = 0;
        let ok = unsafe { GetExitCodeProcess(proc_handle, &raw mut exit_code) };
        unsafe { CloseHandle(proc_handle) };
        ok != 0 && exit_code == STILL_ACTIVE
    }

    pub fn ensure_ctrlc_handler_installed() {
        if !HANDLER_INSTALLED.swap(true, Ordering::SeqCst) {
            unsafe {
                SetConsoleCtrlHandler(Some(console_ctrl_handler), 1);
            }
        }
    }

    unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> i32 {
        if ctrl_type == CTRL_C_EVENT
            || ctrl_type == CTRL_BREAK_EVENT
            || ctrl_type == CTRL_CLOSE_EVENT
        {
            let target = ACTIVE_CTRLC_CANCEL
                .lock()
                .ok()
                .and_then(|guard| guard.clone());
            if let Some(handle) = target {
                handle.cancel();
                return 1;
            }
        }
        0
    }
}

#[cfg(not(windows))]
mod unix {
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    unsafe extern "C" {
        fn setpgid(pid: i32, pgid: i32) -> i32;
        fn kill(pid: i32, sig: i32) -> i32;
    }

    const SIGKILL: i32 = 9;

    pub fn configure_process_group(cmd: &mut Command) {
        unsafe {
            cmd.pre_exec(|| {
                if setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    pub fn kill_process_group(pgid: i32) {
        if pgid > 0 {
            unsafe {
                kill(-pgid, SIGKILL);
            }
        }
    }

    pub fn is_pid_alive(pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        unsafe { kill(pid as i32, 0) == 0 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_process_is_reported_alive() {
        assert!(is_process_alive(std::process::id()));
    }

    #[cfg(all(windows, target_pointer_width = "64"))]
    #[test]
    fn win32_job_struct_sizes_match_abi() {
        assert_eq!(
            std::mem::size_of::<win32::JobObjectBasicLimitInformation>(),
            64
        );
        assert_eq!(
            std::mem::size_of::<win32::JobObjectExtendedLimitInformation>(),
            144
        );
    }
}
