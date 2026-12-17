use super::engine::{Counters, Engine, Plan};
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use clash_verge_logging::{Type, logging};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    ffi::OsStr,
    fmt::Write as _,
    io,
    mem::size_of,
    os::{
        windows::ffi::OsStrExt as _,
        windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle},
    },
    process::ExitCode,
    ptr,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _},
    net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions},
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use windows_sys::Win32::{
    Foundation::{ERROR_FILE_NOT_FOUND, HANDLE, LocalFree, WAIT_ABANDONED, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT},
    Security::{Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW, SECURITY_ATTRIBUTES},
    System::{
        Pipes::{GetNamedPipeClientProcessId, GetNamedPipeServerProcessId},
        Threading::{CreateMutexW, GetProcessId, OpenMutexW, ReleaseMutex, TerminateProcess, WaitForSingleObject},
    },
    UI::{
        Shell::{SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW},
        WindowsAndMessaging::SW_HIDE,
    },
};

const HELPER_ARGUMENT: &str = "--application-proxy-helper";
const HELPER_MUTEX_NAME: &str = r"Local\ClashVerge-ApplicationProxy-Helper-Lock";
const MAX_FRAME: usize = 8 * 1024 * 1024;
// Calibrated against ProxyBridge_Stop() in third-party/ProxyBridge/Windows/src/ProxyBridge.c:
// WinDivert threads (8s), handshake drain (up to 35s), firewall thread (up to 20s), relay pool (6s).
// Typical stops finish in <1s; 15s graceful + 4s exit + 1s fallback avoids false timeouts on busy relays
// while keeping interactive shutdown bounded.
const GRACEFUL_SHUTDOWN_MAX: Duration = Duration::from_secs(15);
const EXIT_WAIT_MAX: Duration = Duration::from_secs(4);
const FALLBACK_EXIT_WAIT_MAX: Duration = Duration::from_secs(1);
const STARTUP_CLEANUP_WAIT: Duration = Duration::from_secs(2);
const SYNCHRONIZE: u32 = 0x0010_0000;
const MUTEX_MODIFY_STATE: u32 = 0x0001;
const HELPER_MUTEX_ACQUIRE_WAIT_MS: u32 = 50;

#[derive(Debug, Deserialize, Serialize)]
enum Request {
    Apply(Plan),
    Sample,
    Shutdown,
}

#[derive(Debug, Deserialize, Serialize)]
enum Reply {
    Ready,
    Applied,
    Stopped,
    Stats(Vec<(u32, Counters)>),
    Error(String),
}

trait ProxyEngine {
    fn apply(&mut self, plan: Plan) -> Result<()>;
    fn snapshot(&mut self) -> Result<Vec<(u32, Counters)>>;
    fn stop(&mut self) -> Result<()>;
}

impl ProxyEngine for Engine {
    fn apply(&mut self, plan: Plan) -> Result<()> {
        Self::apply(self, plan)
    }

    fn snapshot(&mut self) -> Result<Vec<(u32, Counters)>> {
        Self::snapshot(self)
    }

    fn stop(&mut self) -> Result<()> {
        Self::stop(self)
    }
}

/// Cross-process session mutex held by the active helper process until after `ProxyBridge_Stop()`
/// finishes (and automatically released by the Windows kernel if the helper crashes).
struct HelperInstanceGuard {
    handle: OwnedHandle,
}

impl HelperInstanceGuard {
    fn try_acquire(name: &str) -> Result<Option<Self>> {
        let mut descriptor = ptr::null_mut();
        // Grant full access to owner/SYSTEM/Administrators and SYNCHRONIZE | MUTEX_MODIFY_STATE
        // to authenticated session users so an unelevated main process can probe an elevated helper.
        let sddl = wide("D:P(A;;GA;;;OW)(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x00100001;;;AU)");
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), 1, &mut descriptor, ptr::null_mut())
        } == 0
        {
            return Err(io::Error::last_os_error()).context("Creating the application proxy helper mutex ACL");
        }
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let wide_name = wide(name);
        let raw = unsafe { CreateMutexW(&attributes, 0, wide_name.as_ptr()) };
        let last_err = io::Error::last_os_error();
        unsafe { LocalFree(descriptor) };
        if raw.is_null() {
            return Err(last_err).context("Creating the application proxy helper instance mutex");
        }
        // SAFETY: `raw` is a newly created or opened mutex handle owned by this function.
        let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
        // Bounded wait avoids false contention with a microsecond `external_helper_alive()` probe.
        let status = unsafe { WaitForSingleObject(handle.as_raw_handle() as HANDLE, HELPER_MUTEX_ACQUIRE_WAIT_MS) };
        match status {
            WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(Some(Self { handle })),
            WAIT_TIMEOUT => Ok(None),
            WAIT_FAILED => Err(io::Error::last_os_error()).context("Acquiring the application proxy helper mutex"),
            other => bail!("Unexpected WaitForSingleObject status {other} for helper mutex"),
        }
    }
}

impl Drop for HelperInstanceGuard {
    fn drop(&mut self) {
        let _ = unsafe { ReleaseMutex(self.handle.as_raw_handle() as HANDLE) };
    }
}

fn is_named_helper_mutex_held(name: &str) -> bool {
    let wide_name = wide(name);
    let raw = unsafe { OpenMutexW(SYNCHRONIZE | MUTEX_MODIFY_STATE, 0, wide_name.as_ptr()) };
    if raw.is_null() {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) {
            return false;
        }
        // ACCESS_DENIED or unexpected error on an existing mutex: fail closed (assume held).
        logging!(
            warn,
            Type::System,
            "Could not open application proxy helper mutex for probing: {err}"
        );
        return true;
    }
    // SAFETY: `raw` is a valid mutex handle returned by `OpenMutexW`.
    let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
    let status = unsafe { WaitForSingleObject(handle.as_raw_handle() as HANDLE, 0) };
    match status {
        WAIT_OBJECT_0 | WAIT_ABANDONED => {
            let _ = unsafe { ReleaseMutex(handle.as_raw_handle() as HANDLE) };
            false
        }
        WAIT_TIMEOUT => true,
        _ => true,
    }
}

pub fn external_helper_alive() -> bool {
    is_named_helper_mutex_held(HELPER_MUTEX_NAME)
}

#[derive(Clone, Debug)]
pub struct ChildProcess {
    pid: u32,
    handle: Arc<OwnedHandle>,
}

impl ChildProcess {
    #[cfg(test)]
    pub(super) fn from_raw_handle_for_test(pid: u32, raw: HANDLE) -> Result<Self> {
        ensure!(
            !raw.is_null() && pid != 0,
            "Invalid application proxy helper process handle"
        );
        // SAFETY: `raw` is a newly created process handle owned by the caller.
        let owned = unsafe { OwnedHandle::from_raw_handle(raw) };
        Ok(Self {
            pid,
            handle: Arc::new(owned),
        })
    }

    pub const fn pid(&self) -> u32 {
        self.pid
    }

    pub fn try_has_exited(&self) -> bool {
        let status = unsafe { WaitForSingleObject(self.handle.as_raw_handle() as HANDLE, 0) };
        status == WAIT_OBJECT_0
    }

    pub async fn wait_exit(&self, budget: Duration) -> Result<bool> {
        if self.try_has_exited() {
            return Ok(true);
        }
        if budget.is_zero() {
            return Ok(false);
        }
        let handle = Arc::clone(&self.handle);
        let timeout_ms = u32::try_from(budget.as_millis()).unwrap_or(u32::MAX - 1);
        tokio::task::spawn_blocking(move || {
            let status = unsafe { WaitForSingleObject(handle.as_raw_handle() as HANDLE, timeout_ms) };
            match status {
                WAIT_OBJECT_0 => Ok(true),
                WAIT_TIMEOUT => Ok(false),
                WAIT_FAILED => Err(io::Error::last_os_error()).context("Waiting for application proxy helper exit"),
                other => bail!("Unexpected WaitForSingleObject status {other} while waiting for helper exit"),
            }
        })
        .await
        .context("Joining application proxy helper exit wait task")?
    }

    /// Abnormal fallback only; unelevated parents cannot terminate an elevated helper
    /// (Windows returns `ERROR_ACCESS_DENIED`), which callers handle gracefully.
    pub fn terminate_fallback(&self) -> io::Result<()> {
        if unsafe { TerminateProcess(self.handle.as_raw_handle() as HANDLE, 1) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum StopFailureKind {
    CoreStopFailed,
    IpcFailed,
    ExitTimeout,
}

#[derive(Debug)]
pub struct StopOutcome {
    pub failure_kind: Option<StopFailureKind>,
    pub error: Option<anyhow::Error>,
    pub process_exited: bool,
    pub pid: Option<u32>,
    pub unexited_process: Option<ChildProcess>,
}

async fn read<T: DeserializeOwned>(pipe: &mut (impl AsyncRead + Unpin + Send)) -> Result<T> {
    let length = pipe.read_u32_le().await? as usize;
    ensure!(
        (1..=MAX_FRAME).contains(&length),
        "Invalid application proxy frame length"
    );
    let mut body = vec![0; length];
    pipe.read_exact(&mut body).await?;
    Ok(serde_json::from_slice(&body)?)
}

async fn write(pipe: &mut (impl AsyncWrite + Unpin + Send), frame: &(impl Serialize + Sync)) -> Result<()> {
    let body = serde_json::to_vec(frame)?;
    ensure!(body.len() <= MAX_FRAME, "Application proxy frame too large");
    pipe.write_u32_le(body.len() as u32).await?;
    pipe.write_all(&body).await?;
    pipe.flush().await?;
    Ok(())
}

fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain([0]).collect()
}

fn pipe_name(pid: u32, nonce: &str) -> String {
    format!(r"\\.\pipe\ClashVerge-ApplicationProxy-{pid}-{nonce}")
}

fn pipe_server(name: &str) -> Result<NamedPipeServer> {
    let mut descriptor = ptr::null_mut();
    let sddl = wide("D:P(A;;GA;;;OW)(A;;GRGW;;;BA)(A;;GRGW;;;SY)");
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), 1, &mut descriptor, ptr::null_mut())
    } == 0
    {
        return Err(io::Error::last_os_error()).context("Creating the application proxy pipe ACL");
    }
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    let result = unsafe {
        ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .max_instances(1)
            .create_with_security_attributes_raw(name, (&mut attributes as *mut SECURITY_ATTRIBUTES).cast())
    };
    unsafe { LocalFree(descriptor) };
    Ok(result?)
}

fn launch(pid: u32, nonce: String) -> Result<ChildProcess> {
    let exe = wide(std::env::current_exe()?);
    let verb = wide("runas");
    let args = wide(format!("{HELPER_ARGUMENT} {pid} {nonce}"));
    let mut execution = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: verb.as_ptr(),
        lpFile: exe.as_ptr(),
        lpParameters: args.as_ptr(),
        nShow: SW_HIDE,
        ..Default::default()
    };
    if unsafe { ShellExecuteExW(&mut execution) } == 0 {
        return Err(io::Error::last_os_error()).context("Starting the elevated application proxy helper");
    }
    ensure!(
        !execution.hProcess.is_null(),
        "ShellExecuteExW did not return a helper process handle"
    );
    // Wrap immediately so the handle is always closed on any error path.
    let owned = unsafe { OwnedHandle::from_raw_handle(execution.hProcess) };
    let child_pid = unsafe { GetProcessId(owned.as_raw_handle() as HANDLE) };
    ensure!(child_pid != 0, "Could not identify the application proxy helper");
    Ok(ChildProcess {
        pid: child_pid,
        handle: Arc::new(owned),
    })
}

async fn finish_process_exit(
    process: ChildProcess,
    exit_budget: Duration,
    fallback_budget: Duration,
) -> (Option<ChildProcess>, Option<anyhow::Error>) {
    match process.wait_exit(exit_budget).await {
        Ok(true) => return (None, None),
        Ok(false) => {}
        Err(error) => {
            logging!(
                warn,
                Type::System,
                "Waiting for application proxy helper PID {} failed: {error:#}",
                process.pid()
            );
            return (Some(process), Some(error));
        }
    }

    logging!(
        warn,
        Type::System,
        "Application proxy helper PID {} did not exit within {} ms after pipe close; attempting fallback termination",
        process.pid(),
        exit_budget.as_millis()
    );
    if let Err(error) = process.terminate_fallback() {
        logging!(
            warn,
            Type::System,
            "Fallback termination of application proxy helper PID {} failed: {error}",
            process.pid()
        );
    }

    match process.wait_exit(fallback_budget).await {
        Ok(true) => (None, None),
        Ok(false) => (
            Some(process),
            Some(anyhow!(
                "Application proxy helper did not exit within the shutdown timeout"
            )),
        ),
        Err(error) => (Some(process), Some(error)),
    }
}

enum GracefulShutdownResult {
    Stopped,
    CoreStopFailed(anyhow::Error),
    IpcFailed(anyhow::Error),
}

async fn request_graceful_shutdown<P>(pipe: &mut P, budget: Duration) -> GracefulShutdownResult
where
    P: AsyncRead + AsyncWrite + Unpin + Send,
{
    if budget.is_zero() {
        return GracefulShutdownResult::IpcFailed(anyhow!(
            "Shutdown budget exhausted before requesting graceful helper stop"
        ));
    }
    let reply = match timeout(budget, async {
        write(pipe, &Request::Shutdown).await?;
        read::<Reply>(pipe).await
    })
    .await
    {
        Ok(Ok(reply)) => reply,
        Ok(Err(error)) => return GracefulShutdownResult::IpcFailed(error),
        Err(_) => {
            return GracefulShutdownResult::IpcFailed(anyhow!(
                "Timed out waiting for application proxy helper shutdown confirmation"
            ));
        }
    };
    match reply {
        Reply::Stopped => GracefulShutdownResult::Stopped,
        Reply::Error(error) => GracefulShutdownResult::CoreStopFailed(anyhow!("ProxyBridge stop failed: {error}")),
        other => {
            GracefulShutdownResult::IpcFailed(anyhow!("Unexpected application proxy shutdown response: {other:?}"))
        }
    }
}

fn split_shutdown_budgets(remaining: Duration) -> (Duration, Duration, Duration) {
    let graceful = remaining.mul_f32(0.75).min(GRACEFUL_SHUTDOWN_MAX);
    let after_graceful = remaining.saturating_sub(graceful);
    let exit_wait = after_graceful.mul_f32(0.8).min(EXIT_WAIT_MAX);
    let fallback_wait = after_graceful.saturating_sub(exit_wait).min(FALLBACK_EXIT_WAIT_MAX);
    (graceful, exit_wait, fallback_wait)
}

async fn stop_transport<P>(pipe: Option<P>, process: Option<ChildProcess>, deadline: Instant) -> StopOutcome
where
    P: AsyncRead + AsyncWrite + Unpin + Send,
{
    let pid = process.as_ref().map(ChildProcess::pid);
    let initial_remaining = deadline.saturating_duration_since(Instant::now());
    let (graceful_budget, exit_cap, fallback_cap) = split_shutdown_budgets(initial_remaining);

    let (mut failure_kind, mut error) = match pipe {
        Some(mut pipe) => {
            let outcome = request_graceful_shutdown(&mut pipe, graceful_budget).await;
            // Always close the pipe before waiting on process exit so a wedged/disconnected helper observes EOF.
            drop(pipe);
            match outcome {
                GracefulShutdownResult::Stopped => (None, None),
                GracefulShutdownResult::CoreStopFailed(err) => (Some(StopFailureKind::CoreStopFailed), Some(err)),
                GracefulShutdownResult::IpcFailed(err) => (Some(StopFailureKind::IpcFailed), Some(err)),
            }
        }
        None => (
            Some(StopFailureKind::IpcFailed),
            Some(anyhow!(
                "Application proxy control pipe was already closed after a prior IPC timeout or error"
            )),
        ),
    };

    let Some(process) = process else {
        return StopOutcome {
            failure_kind,
            error,
            process_exited: true,
            pid,
            unexited_process: None,
        };
    };

    let remaining = deadline.saturating_duration_since(Instant::now());
    let exit_budget = remaining.min(exit_cap);
    let fallback_budget = remaining.saturating_sub(exit_budget).min(fallback_cap);
    let (unexited_process, exit_error) = finish_process_exit(process, exit_budget, fallback_budget).await;
    let process_exited = unexited_process.is_none();
    if let Some(exit_err) = exit_error
        && error.is_none()
    {
        failure_kind = Some(StopFailureKind::ExitTimeout);
        error = Some(exit_err);
    }
    StopOutcome {
        failure_kind,
        error,
        process_exited,
        pid,
        unexited_process,
    }
}

pub struct Helper {
    // Set to `None` immediately after any IPC timeout, cancel, or I/O error so a half-framed
    // stream or stale late reply is never reused for subsequent commands.
    pipe: Option<NamedPipeServer>,
    process: ChildProcess,
}

impl Helper {
    pub async fn start(cancel: &CancellationToken) -> Result<Self, (anyhow::Error, Option<ChildProcess>)> {
        if cancel.is_cancelled() {
            return Err((anyhow!("Application proxy helper startup cancelled"), None));
        }
        if external_helper_alive() {
            return Err((
                anyhow!("A previous application proxy helper is still running; wait for it to exit and retry"),
                None,
            ));
        }
        let mut bytes = [0; 16];
        if let Err(error) = getrandom::fill(&mut bytes) {
            return Err((anyhow!("{error}"), None));
        }
        let mut nonce = String::with_capacity(32);
        for byte in bytes {
            if let Err(error) = write!(nonce, "{byte:02x}") {
                return Err((anyhow!("{error}"), None));
            }
        }
        let pid = std::process::id();
        let mut pipe = match pipe_server(&pipe_name(pid, &nonce)) {
            Ok(pipe) => pipe,
            Err(error) => return Err((error, None)),
        };

        let mut launch_task = tokio::task::spawn_blocking(move || launch(pid, nonce));
        let launch_result = tokio::select! {
            res = &mut launch_task => Some(res),
            () = cancel.cancelled() => None,
        };
        let process = match launch_result {
            Some(Ok(Ok(process))) => process,
            Some(Ok(Err(error))) => return Err((error, None)),
            Some(Err(error)) => return Err((anyhow!(error), None)),
            None => {
                // Drop pipe first so if UAC is later accepted, the helper fails to open the pipe
                // and exits immediately without touching ProxyBridge; also clean up its handle.
                drop(pipe);
                tokio::spawn(async move {
                    if let Ok(Ok(process)) = launch_task.await {
                        let _ = finish_process_exit(process, STARTUP_CLEANUP_WAIT, Duration::from_millis(500)).await;
                    }
                });
                return Err((
                    anyhow!("Application proxy helper startup cancelled while waiting for elevation"),
                    None,
                ));
            }
        };

        let handshake = tokio::select! {
            res = async {
                timeout(Duration::from_secs(15), pipe.connect())
                    .await
                    .context("Timed out waiting for application proxy helper connection")??;
                let mut peer = 0;
                ensure!(
                    unsafe { GetNamedPipeClientProcessId(pipe.as_raw_handle() as HANDLE, &mut peer) } != 0
                        && peer == process.pid(),
                    "Unexpected application proxy pipe client"
                );
                ensure!(
                    matches!(
                        timeout(Duration::from_secs(5), read::<Reply>(&mut pipe))
                            .await
                            .context("Timed out waiting for application proxy helper handshake")??,
                        Reply::Ready
                    ),
                    "Unexpected application proxy handshake"
                );
                Ok::<(), anyhow::Error>(())
            } => res,
            () = cancel.cancelled() => Err(anyhow!("Application proxy helper handshake cancelled")),
        };
        if let Err(error) = handshake {
            drop(pipe);
            let (unexited, _) = finish_process_exit(process, STARTUP_CLEANUP_WAIT, Duration::from_millis(500)).await;
            return Err((error, unexited));
        }
        Ok(Self {
            pipe: Some(pipe),
            process,
        })
    }

    pub fn has_exited(&self) -> bool {
        self.process.try_has_exited()
    }

    pub const fn is_pipe_healthy(&self) -> bool {
        self.pipe.is_some()
    }

    async fn call(&mut self, request: Request, deadline: Duration, cancel: &CancellationToken) -> Result<Reply> {
        call_pipe(&mut self.pipe, request, deadline, cancel).await
    }

    pub async fn apply(&mut self, plan: Plan, cancel: &CancellationToken) -> Result<()> {
        ensure!(
            matches!(
                self.call(Request::Apply(plan), Duration::from_secs(65), cancel).await?,
                Reply::Applied
            ),
            "Unexpected application proxy response"
        );
        Ok(())
    }

    pub async fn sample(&mut self, cancel: &CancellationToken) -> Result<Vec<(u32, Counters)>> {
        self.sample_within(Duration::from_secs(3), cancel).await
    }

    pub async fn sample_within(
        &mut self,
        deadline: Duration,
        cancel: &CancellationToken,
    ) -> Result<Vec<(u32, Counters)>> {
        match self.call(Request::Sample, deadline, cancel).await? {
            Reply::Stats(stats) => Ok(stats),
            _ => bail!("Unexpected application proxy response"),
        }
    }

    pub async fn stop_until(self, deadline: Instant) -> StopOutcome {
        stop_transport(self.pipe, Some(self.process), deadline).await
    }
}

async fn call_pipe<P>(
    pipe_slot: &mut Option<P>,
    request: Request,
    deadline: Duration,
    cancel: &CancellationToken,
) -> Result<Reply>
where
    P: AsyncRead + AsyncWrite + Unpin + Send,
{
    let Some(pipe) = pipe_slot.as_mut() else {
        bail!("Application proxy control pipe is closed");
    };
    let io_result = tokio::select! {
        res = timeout(deadline, async {
            write(pipe, &request).await?;
            read::<Reply>(pipe).await
        }) => match res {
            Ok(inner) => inner,
            Err(_) => Err(anyhow!("Application proxy helper timed out")),
        },
        () = cancel.cancelled() => Err(anyhow!("Application proxy helper request cancelled")),
    };
    match io_result {
        Ok(Reply::Error(error)) => bail!("{error}"),
        Ok(reply) => Ok(reply),
        Err(error) => {
            // Poison and drop the pipe so no subsequent request can read stale/misframed bytes.
            *pipe_slot = None;
            Err(error)
        }
    }
}

#[cfg(test)]
async fn serve_with_engine<P, E>(pipe: &mut P, engine: &mut E) -> Result<()>
where
    P: AsyncRead + AsyncWrite + Unpin + Send,
    E: ProxyEngine,
{
    serve_with_engine_and_pause(pipe, engine, || false).await
}

async fn serve_with_engine_and_pause<P, E, F>(pipe: &mut P, engine: &mut E, is_paused: F) -> Result<()>
where
    P: AsyncRead + AsyncWrite + Unpin + Send,
    E: ProxyEngine,
    F: Fn() -> bool + Send + Sync,
{
    write(pipe, &Reply::Ready).await?;
    let mut stopped_explicitly = false;
    let result = async {
        loop {
            let request = tokio::select! {
                req = read::<Request>(pipe) => req?,
                () = async {
                    loop {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        if is_paused() {
                            break;
                        }
                    }
                } => {
                    break Ok(());
                }
            };
            match request {
                Request::Apply(plan) => {
                    let reply = match engine.apply(plan) {
                        Ok(()) => Reply::Applied,
                        Err(error) => Reply::Error(format!("{error:#}")),
                    };
                    write(pipe, &reply).await?;
                }
                Request::Sample => {
                    let reply = match engine.snapshot() {
                        Ok(stats) => Reply::Stats(stats),
                        Err(error) => Reply::Error(format!("{error:#}")),
                    };
                    write(pipe, &reply).await?;
                }
                Request::Shutdown => {
                    stopped_explicitly = true;
                    match engine.stop() {
                        Ok(()) => {
                            write(pipe, &Reply::Stopped).await?;
                            break Ok(());
                        }
                        Err(error) => {
                            let _ = write(pipe, &Reply::Error(format!("{error:#}"))).await;
                            break Err(error);
                        }
                    }
                }
            }
        }
    }
    .await;
    if !stopped_explicitly {
        let stopped = engine.stop();
        return result.and(stopped);
    }
    result
}

async fn serve(pid: u32, nonce: &str) -> Result<()> {
    serve_with_mutex(pid, nonce, HELPER_MUTEX_NAME).await
}

async fn serve_with_mutex(pid: u32, nonce: &str, mutex_name: &str) -> Result<()> {
    let mut pipe = ClientOptions::new().open(pipe_name(pid, nonce))?;
    let mut peer = 0;
    ensure!(
        unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle() as HANDLE, &mut peer) } != 0 && peer == pid,
        "Unexpected application proxy pipe server"
    );
    let Some(_instance_guard) = HelperInstanceGuard::try_acquire(mutex_name)? else {
        let _ = write(
            &mut pipe,
            &Reply::Error("Another application proxy helper is already running".into()),
        )
        .await;
        bail!("Another application proxy helper is already running");
    };
    let mut engine = Engine::default();
    serve_with_engine_and_pause(
        &mut pipe,
        &mut engine,
        super::maintenance::is_current_install_maintenance_paused,
    )
    .await
}

pub fn run_helper() -> Option<ExitCode> {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(OsStr::new(HELPER_ARGUMENT)) {
        return None;
    }
    let mut run = || -> Result<()> {
        let pid = args.next().context("Missing application proxy parent PID")?;
        let pid = pid.to_str().context("Invalid parent PID")?.parse()?;
        let nonce = args.next().context("Missing application proxy nonce")?;
        let nonce = nonce.to_str().context("Invalid nonce")?;
        ensure!(
            nonce.len() == 32 && nonce.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "Invalid nonce"
        );
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(serve(pid, nonce))
    };
    Some(if run().is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "tests assert by panicking")]
mod tests {
    use super::*;
    use std::os::windows::io::IntoRawHandle as _;
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct FakeEngine {
        stop_calls: Arc<AtomicUsize>,
        stop_completed: Arc<AtomicBool>,
        stop_error: Option<String>,
        stop_delay: Duration,
    }

    impl FakeEngine {
        fn ok(stop_calls: Arc<AtomicUsize>, stop_completed: Arc<AtomicBool>) -> Self {
            Self {
                stop_calls,
                stop_completed,
                stop_error: None,
                stop_delay: Duration::ZERO,
            }
        }
    }

    impl ProxyEngine for FakeEngine {
        fn apply(&mut self, _plan: Plan) -> Result<()> {
            Ok(())
        }

        fn snapshot(&mut self) -> Result<Vec<(u32, Counters)>> {
            Ok(Vec::new())
        }

        fn stop(&mut self) -> Result<()> {
            self.stop_calls.fetch_add(1, Ordering::SeqCst);
            if !self.stop_delay.is_zero() {
                std::thread::sleep(self.stop_delay);
            }
            self.stop_completed.store(true, Ordering::SeqCst);
            if let Some(error) = &self.stop_error {
                bail!("{error}");
            }
            Ok(())
        }
    }

    fn spawn_sleeping_child() -> ChildProcess {
        let child = Command::new("ping.exe")
            .args(["-n", "30", "127.0.0.1"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn child process");
        let pid = child.id();
        let raw = child.into_raw_handle() as HANDLE;
        ChildProcess::from_raw_handle_for_test(pid, raw).expect("wrap child process handle")
    }

    fn spawn_exiting_child() -> ChildProcess {
        let child = Command::new("cmd.exe")
            .args(["/C", "exit 0"])
            .spawn()
            .expect("spawn short-lived child process");
        let pid = child.id();
        let raw = child.into_raw_handle() as HANDLE;
        ChildProcess::from_raw_handle_for_test(pid, raw).expect("wrap child process handle")
    }

    #[tokio::test]
    async fn local_owner_can_complete_the_control_handshake_and_shutdown_ack() -> Result<()> {
        let pid = std::process::id();
        let mut secret = [0u8; 16];
        getrandom::fill(&mut secret).map_err(|error| anyhow!("{error}"))?;
        let nonce = secret.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
        let mut pipe = pipe_server(&pipe_name(pid, &nonce))?;
        let test_mutex = format!(r"Local\ClashVerge-HandshakeTest-{pid}-{nonce}");
        let peer = tokio::spawn(async move { serve_with_mutex(pid, &nonce, &test_mutex).await });
        timeout(Duration::from_secs(5), async {
            pipe.connect().await?;
            ensure!(matches!(read(&mut pipe).await?, Reply::Ready));
            write(&mut pipe, &Request::Shutdown).await?;
            ensure!(matches!(read(&mut pipe).await?, Reply::Stopped));
            peer.await??;
            Ok::<(), anyhow::Error>(())
        })
        .await??;
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_sends_stopped_only_after_engine_stop_completes() -> Result<()> {
        let (mut client, mut server) = tokio::io::duplex(4096);
        let stop_calls = Arc::new(AtomicUsize::new(0));
        let stop_completed = Arc::new(AtomicBool::new(false));
        let mut engine = FakeEngine {
            stop_calls: Arc::clone(&stop_calls),
            stop_completed: Arc::clone(&stop_completed),
            stop_error: None,
            stop_delay: Duration::from_millis(60),
        };
        let helper = tokio::spawn(async move { serve_with_engine(&mut server, &mut engine).await });

        ensure!(matches!(read::<Reply>(&mut client).await?, Reply::Ready));
        let child = spawn_exiting_child();
        let outcome = stop_transport(Some(client), Some(child), Instant::now() + Duration::from_secs(3)).await;
        assert!(outcome.error.is_none(), "unexpected error: {:?}", outcome.error);
        assert!(outcome.process_exited);
        assert!(outcome.unexited_process.is_none());
        assert!(stop_completed.load(Ordering::SeqCst));
        assert_eq!(stop_calls.load(Ordering::SeqCst), 1);
        helper.await??;
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_propagates_proxybridge_stop_failure_after_stop_runs() -> Result<()> {
        let (mut client, mut server) = tokio::io::duplex(4096);
        let stop_calls = Arc::new(AtomicUsize::new(0));
        let stop_completed = Arc::new(AtomicBool::new(false));
        let mut engine = FakeEngine {
            stop_calls: Arc::clone(&stop_calls),
            stop_completed: Arc::clone(&stop_completed),
            stop_error: Some("WinDivert handle busy".into()),
            stop_delay: Duration::ZERO,
        };
        let helper = tokio::spawn(async move { serve_with_engine(&mut server, &mut engine).await });

        ensure!(matches!(read::<Reply>(&mut client).await?, Reply::Ready));
        let outcome = stop_transport(Some(client), None, Instant::now() + Duration::from_secs(2)).await;
        assert_eq!(outcome.failure_kind, Some(StopFailureKind::CoreStopFailed));
        let error = outcome.error.expect("stop failure should propagate");
        assert!(error.to_string().contains("WinDivert handle busy"), "{error:#}");
        assert_eq!(stop_calls.load(Ordering::SeqCst), 1);
        assert!(helper.await?.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn parent_pipe_disconnect_still_stops_engine() -> Result<()> {
        let (mut client, mut server) = tokio::io::duplex(4096);
        let stop_calls = Arc::new(AtomicUsize::new(0));
        let stop_completed = Arc::new(AtomicBool::new(false));
        let mut engine = FakeEngine::ok(Arc::clone(&stop_calls), Arc::clone(&stop_completed));
        let helper = tokio::spawn(async move { serve_with_engine(&mut server, &mut engine).await });

        ensure!(matches!(read::<Reply>(&mut client).await?, Reply::Ready));
        drop(client);
        assert!(helper.await?.is_err());
        assert!(stop_completed.load(Ordering::SeqCst));
        assert_eq!(stop_calls.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[tokio::test]
    async fn stop_timeout_falls_back_to_terminating_stuck_child_process() -> Result<()> {
        let (client, server) = tokio::io::duplex(4096);
        let child = spawn_sleeping_child();
        assert!(!child.try_has_exited());

        // Hold `server` open without replying so graceful shutdown times out and triggers fallback.
        let _keep_open = server;
        let outcome = stop_transport(
            Some(client),
            Some(child.clone()),
            Instant::now() + Duration::from_millis(500),
        )
        .await;
        assert_eq!(outcome.failure_kind, Some(StopFailureKind::IpcFailed));
        assert!(outcome.error.is_some());
        assert!(outcome.process_exited);
        assert!(outcome.unexited_process.is_none());
        assert!(child.try_has_exited());
        Ok(())
    }

    #[tokio::test]
    async fn poisoned_pipe_skips_ipc_shutdown_and_waits_for_process_exit() -> Result<()> {
        let child = spawn_exiting_child();
        let outcome = stop_transport::<tokio::io::DuplexStream>(
            None,
            Some(child.clone()),
            Instant::now() + Duration::from_secs(2),
        )
        .await;
        assert_eq!(outcome.failure_kind, Some(StopFailureKind::IpcFailed));
        assert!(outcome.process_exited);
        assert!(outcome.unexited_process.is_none());
        assert!(child.try_has_exited());
        Ok(())
    }

    #[test]
    fn named_helper_mutex_blocks_second_holder_until_released() -> Result<()> {
        let mutex_name = format!(r"Local\ClashVerge-HelperGuardTest-{}", std::process::id());
        assert!(!is_named_helper_mutex_held(&mutex_name));

        let guard = HelperInstanceGuard::try_acquire(&mutex_name)?.expect("first acquire should succeed");
        // Probe from another OS thread because Windows mutexes are re-entrant on the owning thread.
        let name_for_thread = mutex_name.clone();
        let seen_held = std::thread::spawn(move || is_named_helper_mutex_held(&name_for_thread))
            .join()
            .expect("join mutex probe thread");
        assert!(seen_held, "second thread must observe helper mutex as held");

        let name_for_second = mutex_name.clone();
        let second_acquired = std::thread::spawn(move || {
            HelperInstanceGuard::try_acquire(&name_for_second)
                .expect("try_acquire")
                .is_some()
        })
        .join()
        .expect("join second acquire thread");
        assert!(!second_acquired, "second helper must not acquire held mutex");

        drop(guard);
        let name_after_drop = mutex_name.clone();
        let seen_after_drop = std::thread::spawn(move || is_named_helper_mutex_held(&name_after_drop))
            .join()
            .expect("join post-drop probe thread");
        assert!(!seen_after_drop, "mutex must be released once guard drops");

        let reacquired = std::thread::spawn(move || {
            HelperInstanceGuard::try_acquire(&mutex_name)
                .expect("reacquire after drop")
                .is_some()
        })
        .join()
        .expect("join reacquire thread");
        assert!(reacquired, "new helper must acquire mutex after prior guard drops");
        Ok(())
    }

    #[tokio::test]
    async fn call_pipe_poisons_stream_on_timeout_and_cancellation() -> Result<()> {
        // Case 1: Timeout poisons the pipe and immediately rejects follow-up requests.
        let (client, _server) = tokio::io::duplex(4096);
        let mut pipe = Some(client);
        let cancel = CancellationToken::new();
        let err = call_pipe(&mut pipe, Request::Sample, Duration::from_millis(50), &cancel)
            .await
            .expect_err("stalled server must time out");
        assert!(err.to_string().contains("timed out"));
        assert!(pipe.is_none(), "pipe must be poisoned after timeout");
        let second_err = call_pipe(&mut pipe, Request::Sample, Duration::from_secs(1), &cancel)
            .await
            .expect_err("poisoned pipe must reject subsequent requests immediately");
        assert!(second_err.to_string().contains("closed"));

        // Case 2: Cancellation poisons the pipe immediately.
        let (client2, _server2) = tokio::io::duplex(4096);
        let mut pipe2 = Some(client2);
        let cancel2 = CancellationToken::new();
        let cancel_trigger = cancel2.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            cancel_trigger.cancel();
        });
        let cancel_err = call_pipe(&mut pipe2, Request::Sample, Duration::from_secs(5), &cancel2)
            .await
            .expect_err("cancelled call must fail");
        assert!(cancel_err.to_string().contains("cancelled"));
        assert!(pipe2.is_none(), "pipe must be poisoned after cancellation");
        Ok(())
    }

    #[tokio::test]
    async fn maintenance_pause_stops_helper_engine_gracefully_without_shutdown_request() -> Result<()> {
        let (mut client, mut server) = tokio::io::duplex(4096);
        let paused = Arc::new(AtomicBool::new(false));
        let stop_calls = Arc::new(AtomicUsize::new(0));
        let stopped = Arc::new(AtomicBool::new(false));
        let mut engine = FakeEngine {
            stop_calls: Arc::clone(&stop_calls),
            stop_completed: Arc::clone(&stopped),
            stop_error: None,
            stop_delay: Duration::ZERO,
        };
        let paused_for_server = Arc::clone(&paused);
        let server_task = tokio::spawn(async move {
            serve_with_engine_and_pause(&mut server, &mut engine, move || {
                paused_for_server.load(Ordering::Acquire)
            })
            .await
        });

        assert!(matches!(read::<Reply>(&mut client).await?, Reply::Ready));
        paused.store(true, Ordering::Release);
        server_task.await??;
        assert!(
            stopped.load(Ordering::Acquire),
            "maintenance pause must call engine.stop() even without Request::Shutdown"
        );
        Ok(())
    }
}
