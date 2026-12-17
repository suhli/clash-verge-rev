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
use windows_sys::Win32::{
    Foundation::{HANDLE, LocalFree, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT},
    Security::{Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW, SECURITY_ATTRIBUTES},
    System::{
        Pipes::{GetNamedPipeClientProcessId, GetNamedPipeServerProcessId},
        Threading::{GetProcessId, TerminateProcess, WaitForSingleObject},
    },
    UI::{
        Shell::{SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW},
        WindowsAndMessaging::SW_HIDE,
    },
};

const HELPER_ARGUMENT: &str = "--application-proxy-helper";
const MAX_FRAME: usize = 8 * 1024 * 1024;
const GRACEFUL_SHUTDOWN_MAX: Duration = Duration::from_secs(5);
const EXIT_WAIT_MAX: Duration = Duration::from_secs(3);
const FALLBACK_EXIT_WAIT_MAX: Duration = Duration::from_secs(1);
const STARTUP_CLEANUP_WAIT: Duration = Duration::from_secs(2);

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

pub struct StopOutcome {
    pub error: Option<anyhow::Error>,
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
    let raw = execution.hProcess;
    let owned = unsafe { OwnedHandle::from_raw_handle(raw) };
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

async fn request_graceful_shutdown<P>(pipe: &mut P, budget: Duration) -> Result<()>
where
    P: AsyncRead + AsyncWrite + Unpin + Send,
{
    let reply = timeout(budget, async {
        write(pipe, &Request::Shutdown).await?;
        read::<Reply>(pipe).await
    })
    .await
    .context("Timed out waiting for application proxy helper shutdown confirmation")??;
    match reply {
        Reply::Stopped => Ok(()),
        Reply::Error(error) => bail!("ProxyBridge stop failed: {error}"),
        other => bail!("Unexpected application proxy shutdown response: {other:?}"),
    }
}

fn split_shutdown_budgets(total: Duration) -> (Duration, Duration, Duration) {
    let graceful = total.mul_f32(0.6).min(GRACEFUL_SHUTDOWN_MAX);
    let remaining = total.saturating_sub(graceful);
    let exit_wait = remaining.mul_f32(0.75).min(EXIT_WAIT_MAX);
    let fallback_wait = remaining.saturating_sub(exit_wait).min(FALLBACK_EXIT_WAIT_MAX);
    (graceful, exit_wait, fallback_wait)
}

async fn stop_transport<P>(mut pipe: P, process: Option<ChildProcess>, total_budget: Duration) -> StopOutcome
where
    P: AsyncRead + AsyncWrite + Unpin + Send,
{
    let started = Instant::now();
    let (graceful_budget, exit_cap, fallback_cap) = split_shutdown_budgets(total_budget);
    let mut error = request_graceful_shutdown(&mut pipe, graceful_budget).await.err();
    // Always close the pipe before waiting on process exit so a wedged/disconnected helper observes EOF.
    drop(pipe);

    let Some(process) = process else {
        return StopOutcome {
            error,
            unexited_process: None,
        };
    };

    let remaining = total_budget.saturating_sub(started.elapsed());
    let exit_budget = remaining.min(exit_cap);
    let fallback_budget = remaining.saturating_sub(exit_budget).min(fallback_cap);
    let (unexited_process, exit_error) = finish_process_exit(process, exit_budget, fallback_budget).await;
    if error.is_none() {
        error = exit_error;
    }
    StopOutcome {
        error,
        unexited_process,
    }
}

pub struct Helper {
    pipe: NamedPipeServer,
    process: ChildProcess,
}

impl Helper {
    pub async fn start() -> Result<Self, (anyhow::Error, Option<ChildProcess>)> {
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
        let process = match tokio::task::spawn_blocking(move || launch(pid, nonce)).await {
            Ok(Ok(process)) => process,
            Ok(Err(error)) => return Err((error, None)),
            Err(error) => return Err((anyhow!(error), None)),
        };
        let handshake = async {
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
        }
        .await;
        if let Err(error) = handshake {
            drop(pipe);
            let (unexited, _) = finish_process_exit(process, STARTUP_CLEANUP_WAIT, Duration::from_millis(500)).await;
            return Err((error, unexited));
        }
        Ok(Self { pipe, process })
    }

    pub fn has_exited(&self) -> bool {
        self.process.try_has_exited()
    }

    async fn call(&mut self, request: Request, deadline: Duration) -> Result<Reply> {
        let reply = timeout(deadline, async {
            write(&mut self.pipe, &request).await?;
            read(&mut self.pipe).await
        })
        .await
        .context("Application proxy helper timed out")??;
        match reply {
            Reply::Error(error) => bail!("{error}"),
            reply => Ok(reply),
        }
    }

    pub async fn apply(&mut self, plan: Plan) -> Result<()> {
        ensure!(
            matches!(
                self.call(Request::Apply(plan), Duration::from_secs(65)).await?,
                Reply::Applied
            ),
            "Unexpected application proxy response"
        );
        Ok(())
    }

    pub async fn sample(&mut self) -> Result<Vec<(u32, Counters)>> {
        match self.call(Request::Sample, Duration::from_secs(3)).await? {
            Reply::Stats(stats) => Ok(stats),
            _ => bail!("Unexpected application proxy response"),
        }
    }

    pub async fn stop(self, total_budget: Duration) -> StopOutcome {
        stop_transport(self.pipe, Some(self.process), total_budget).await
    }
}

async fn serve_with_engine<P, E>(pipe: &mut P, engine: &mut E) -> Result<()>
where
    P: AsyncRead + AsyncWrite + Unpin + Send,
    E: ProxyEngine,
{
    write(pipe, &Reply::Ready).await?;
    let mut stopped_explicitly = false;
    let result = async {
        loop {
            match read::<Request>(pipe).await? {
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
    let mut pipe = ClientOptions::new().open(pipe_name(pid, nonce))?;
    let mut peer = 0;
    ensure!(
        unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle() as HANDLE, &mut peer) } != 0 && peer == pid,
        "Unexpected application proxy pipe server"
    );
    let mut engine = Engine::default();
    serve_with_engine(&mut pipe, &mut engine).await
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
        let peer = tokio::spawn(async move { serve(pid, &nonce).await });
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
        let outcome = stop_transport(client, Some(child), Duration::from_secs(3)).await;
        assert!(outcome.error.is_none(), "unexpected error: {:?}", outcome.error);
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
        let outcome = stop_transport(client, None, Duration::from_secs(2)).await;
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
        let outcome = stop_transport(client, Some(child.clone()), Duration::from_millis(500)).await;
        assert!(outcome.error.is_some());
        assert!(outcome.unexited_process.is_none());
        assert!(child.try_has_exited());
        Ok(())
    }
}
