use super::model::{Action, Protocol, Rule};
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    ffi::{CStr, CString, c_char},
    io,
    os::windows::ffi::OsStrExt as _,
    ptr,
    sync::OnceLock,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::HMODULE,
    System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    },
};

const CORE_STATE_STOPPED: i32 = 0;
const CORE_STATE_STOP_FAILED: i32 = 4;

const RECOVERY_BACKOFFS: [Duration; 3] = [Duration::from_secs(2), Duration::from_secs(5), Duration::from_secs(15)];
const RECOVERY_HEALTHY_RESET: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Endpoint {
    pub port: u16,
    pub user: String,
    pub password: String,
    pub send_domain_to_proxy: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Plan {
    pub endpoint: Option<Endpoint>,
    pub bypass_ports: Vec<u16>,
    pub rules: Vec<EngineRule>,
    pub fail_open: bool,
    pub ready: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct EngineRule {
    id: u32,
    pattern: String,
    target_hosts: String,
    target_ports: String,
    target_domains: String,
    protocol: Protocol,
    action: Action,
    enabled: bool,
}

impl From<&Rule> for EngineRule {
    fn from(rule: &Rule) -> Self {
        Self {
            id: rule.id,
            pattern: rule.pattern.clone(),
            target_hosts: rule.target_hosts.clone(),
            target_ports: rule.target_ports.clone(),
            target_domains: rule.target_domains.clone(),
            protocol: rule.protocol,
            action: rule.action,
            enabled: rule.enabled,
        }
    }
}

#[repr(C)]
struct ApplicationRule {
    id: u32,
    action: i32,
    process: *const c_char,
    target_hosts: *const c_char,
    target_ports: *const c_char,
    target_domains: *const c_char,
    protocol: i32,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[repr(C)]
pub struct Counters {
    pub sent: u64,
    pub received: u64,
    pub established: u64,
    pub failed: u64,
    pub connect_ms: u64,
    pub active: u64,
}

type Lifecycle = unsafe extern "C" fn() -> i32;
type Replace = unsafe extern "C" fn(*const ApplicationRule, u32) -> i32;
type Stats = unsafe extern "C" fn(*const u32, *mut Counters, u32) -> i32;
type Match = unsafe extern "C" fn(*const c_char, *const c_char) -> i32;
type AddProxy = unsafe extern "C" fn(i32, *const c_char, u16, *const c_char, *const c_char, i32) -> u32;
type EditProxy = unsafe extern "C" fn(u32, i32, *const c_char, u16, *const c_char, *const c_char, i32) -> i32;
type SetBypassPorts = unsafe extern "C" fn(*const u16, u32);

struct Api {
    start: Lifecycle,
    stop: Lifecycle,
    running: Lifecycle,
    get_engine_state: Option<Lifecycle>,
    replace: Replace,
    stats: Stats,
    match_process: Match,
    add_proxy: AddProxy,
    edit_proxy: EditProxy,
    set_local_bypass_ports: SetBypassPorts,
}

static API: OnceLock<Result<Api, String>> = OnceLock::new();

fn api() -> Result<&'static Api> {
    API.get_or_init(|| Api::load().map_err(|error| format!("{error:#}")))
        .as_ref()
        .map_err(|error| anyhow!("{error}"))
}

impl Api {
    fn load() -> Result<Self> {
        let executable = std::env::current_exe()?;
        let directory = executable.parent().context("Missing application directory")?;
        let path = directory
            .join("resources")
            .join("proxybridge")
            .join("ProxyBridgeCore.dll");
        let name: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        // The module stays loaded until the helper process exits so FreeLibrary can never unmap
        // code while worker threads are still active after a failed stop.
        let module = unsafe {
            LoadLibraryExW(
                name.as_ptr(),
                ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        if module.is_null() {
            return Err(io::Error::last_os_error()).with_context(|| format!("Loading {}", path.display()));
        }

        fn export(module: HMODULE, name: &CStr) -> Result<unsafe extern "system" fn() -> isize> {
            unsafe { GetProcAddress(module, name.as_ptr().cast()) }
                .with_context(|| format!("Missing Core export {}", name.to_string_lossy()))
        }
        fn optional_export(module: HMODULE, name: &CStr) -> Option<unsafe extern "system" fn() -> isize> {
            unsafe { GetProcAddress(module, name.as_ptr().cast()) }
        }
        macro_rules! get {
            ($name:expr, $ty:ty) => {{
                let function = export(module, $name)?;
                // The signatures match the Windows C ABI in ProxyBridge.h.
                unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, $ty>(function) }
            }};
        }
        let get_engine_state = optional_export(module, c"ProxyBridge_GetEngineState").map(|function| unsafe {
            std::mem::transmute::<unsafe extern "system" fn() -> isize, Lifecycle>(function)
        });

        Ok(Self {
            start: get!(c"ProxyBridge_Start", Lifecycle),
            stop: get!(c"ProxyBridge_Stop", Lifecycle),
            running: get!(c"ProxyBridge_ApplicationRunning", Lifecycle),
            get_engine_state,
            replace: get!(c"ProxyBridge_ReplaceApplicationRules", Replace),
            stats: get!(c"ProxyBridge_GetApplicationStats", Stats),
            match_process: get!(c"ProxyBridge_MatchesProcess", Match),
            add_proxy: get!(c"ProxyBridge_AddProxyConfig", AddProxy),
            edit_proxy: get!(c"ProxyBridge_EditProxyConfig", EditProxy),
            set_local_bypass_ports: get!(c"ProxyBridge_SetLocalBypassPorts", SetBypassPorts),
        })
    }
}

pub fn matches(pattern: &CString, image: &CString) -> bool {
    api().is_ok_and(|api| unsafe { (api.match_process)(pattern.as_ptr(), image.as_ptr()) != 0 })
}

trait CoreOps {
    fn start(&self) -> Result<()>;
    fn stop(&self) -> Result<bool>;
    fn running(&self) -> Result<bool>;
    fn engine_state(&self) -> Result<Option<i32>>;
    fn engine_state_if_loaded(&self) -> Option<i32>;
    fn add_proxy(&self, endpoint: &Endpoint, user: &CStr, password: &CStr) -> Result<u32>;
    fn edit_proxy(&self, id: u32, endpoint: &Endpoint, user: &CStr, password: &CStr) -> Result<bool>;
    fn set_local_bypass_ports(&self, ports: &[u16]) -> Result<()>;
    fn replace_rules(&self, wire: &[ApplicationRule]) -> Result<bool>;
    fn stats(&self, ids: &[u32], out: &mut [Counters]) -> Result<bool>;
}

#[derive(Default)]
struct LiveCore;

impl CoreOps for LiveCore {
    fn start(&self) -> Result<()> {
        if unsafe { (api()?.start)() } == 0 {
            bail!("ProxyBridge failed to start: {}", io::Error::last_os_error());
        }
        Ok(())
    }

    fn stop(&self) -> Result<bool> {
        Ok(unsafe { (api()?.stop)() } != 0)
    }

    fn running(&self) -> Result<bool> {
        Ok(unsafe { (api()?.running)() } != 0)
    }

    fn engine_state(&self) -> Result<Option<i32>> {
        Ok(api()?.get_engine_state.map(|f| unsafe { f() }))
    }

    fn engine_state_if_loaded(&self) -> Option<i32> {
        API.get()
            .and_then(|res| res.as_ref().ok())
            .and_then(|api| api.get_engine_state)
            .map(|f| unsafe { f() })
    }

    fn add_proxy(&self, endpoint: &Endpoint, user: &CStr, password: &CStr) -> Result<u32> {
        let host = c"127.0.0.1".as_ptr();
        let send_domain = i32::from(endpoint.send_domain_to_proxy);
        Ok(unsafe { (api()?.add_proxy)(1, host, endpoint.port, user.as_ptr(), password.as_ptr(), send_domain) })
    }

    fn edit_proxy(&self, id: u32, endpoint: &Endpoint, user: &CStr, password: &CStr) -> Result<bool> {
        let host = c"127.0.0.1".as_ptr();
        let send_domain = i32::from(endpoint.send_domain_to_proxy);
        Ok(unsafe {
            (api()?.edit_proxy)(
                id,
                1,
                host,
                endpoint.port,
                user.as_ptr(),
                password.as_ptr(),
                send_domain,
            )
        } != 0)
    }

    fn set_local_bypass_ports(&self, ports: &[u16]) -> Result<()> {
        unsafe {
            (api()?.set_local_bypass_ports)(ports.as_ptr(), ports.len() as u32);
        }
        Ok(())
    }

    fn replace_rules(&self, wire: &[ApplicationRule]) -> Result<bool> {
        Ok(unsafe { (api()?.replace)(wire.as_ptr(), wire.len() as u32) } != 0)
    }

    fn stats(&self, ids: &[u32], out: &mut [Counters]) -> Result<bool> {
        Ok(unsafe { (api()?.stats)(ids.as_ptr(), out.as_mut_ptr(), ids.len() as u32) } != 0)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum EngineState {
    /// Cleanly stopped (or never started); core workers confirmed exited.
    #[default]
    Stopped,
    /// Capture is active and healthy.
    Running,
    /// Capture stopped unexpectedly while `Running`; waiting for bounded recovery backoff
    /// (or recovery budget exhausted) to prevent tight-loop restarts.
    PendingRecovery,
    /// `ProxyBridge_Stop()` failed, or `ProxyBridge_Start()` failed with incomplete rollback
    /// (`CORE_STATE_STOP_FAILED`). Starting again is refused until `stop()` succeeds and
    /// confirms the core reached `CORE_STATE_STOPPED`.
    StopFailed,
}

#[derive(Default)]
struct EngineCore<C> {
    core: C,
    proxy_id: u32,
    state: EngineState,
    endpoint: Option<Endpoint>,
    ids: Vec<u32>,
    recovery_attempts: u32,
    next_recovery_at: Option<Instant>,
    running_since: Option<Instant>,
}

impl<C: CoreOps> EngineCore<C> {
    fn apply_at(&mut self, plan: Plan, now: Instant) -> Result<()> {
        ensure!(
            self.state != EngineState::StopFailed,
            "ProxyBridge failed to stop cleanly; retry stop before applying changes"
        );
        ensure!(plan.rules.len() <= 256, "Too many application rules");
        let endpoint = plan.endpoint.unwrap_or_else(|| Endpoint {
            port: 1,
            ..Endpoint::default()
        });
        ensure!(endpoint.port != 0, "Invalid local SOCKS5 port");
        ensure!(
            endpoint.user.len() <= 255 && endpoint.password.len() <= 255,
            "Invalid SOCKS5 credentials"
        );
        let user = CString::new(endpoint.user.as_bytes())?;
        let password = CString::new(endpoint.password.as_bytes())?;

        let rules: Vec<_> = plan.rules.iter().filter(|rule| rule.enabled).collect();
        let wildcard = CString::new("*")?;
        let mut strings: Vec<(CString, CString, CString, CString)> = Vec::with_capacity(rules.len() + 1);
        strings.push((
            CString::new("verge-mihomo.exe;verge-mihomo-alpha.exe;clash-verge.exe;clash-verge-service.exe")?,
            wildcard.clone(),
            wildcard.clone(),
            wildcard,
        ));
        for rule in &rules {
            ensure!(
                (1..=65535).contains(&rule.id) && !rule.pattern.is_empty(),
                "Invalid application rule"
            );
            ensure!(rule.pattern.len() < 24576, "Application match is too long");
            ensure!(
                rule.target_hosts.len() < 65536 && rule.target_ports.len() < 65536 && rule.target_domains.len() < 65536,
                "Application rule filter is too long"
            );
            strings.push((
                CString::new(rule.pattern.as_bytes())?,
                CString::new(rule.target_hosts.as_bytes())?,
                CString::new(rule.target_ports.as_bytes())?,
                CString::new(rule.target_domains.as_bytes())?,
            ));
        }
        let wire: Vec<_> = std::iter::once(ApplicationRule {
            id: 0,
            action: 1,
            process: strings[0].0.as_ptr(),
            target_hosts: strings[0].1.as_ptr(),
            target_ports: strings[0].2.as_ptr(),
            target_domains: strings[0].3.as_ptr(),
            protocol: 2,
        })
        .chain(
            rules
                .iter()
                .zip(&strings[1..])
                .map(|(rule, (pattern, hosts, ports, domains))| ApplicationRule {
                    id: rule.id,
                    action: match rule.action {
                        Action::Proxy if plan.ready => 0,
                        Action::Proxy if plan.fail_open => 1,
                        Action::Proxy | Action::Block => 2,
                        Action::Direct => 1,
                    },
                    process: pattern.as_ptr(),
                    target_hosts: hosts.as_ptr(),
                    target_ports: ports.as_ptr(),
                    target_domains: domains.as_ptr(),
                    protocol: match rule.protocol {
                        Protocol::Tcp => 0,
                        Protocol::Udp => 1,
                        Protocol::Both => 2,
                    },
                }),
        )
        .collect();

        if self.state == EngineState::PendingRecovery {
            self.stop()?;
        }

        if self.endpoint.as_ref() != Some(&endpoint) {
            self.stop()?;
            if self.proxy_id == 0 {
                self.proxy_id = self.core.add_proxy(&endpoint, &user, &password)?;
                ensure!(self.proxy_id != 0, "Core rejected the local SOCKS5 endpoint");
            } else {
                ensure!(
                    self.core.edit_proxy(self.proxy_id, &endpoint, &user, &password)?,
                    "Core could not update the local SOCKS5 endpoint"
                );
            }
            self.endpoint = Some(endpoint);
        }

        self.core.set_local_bypass_ports(&plan.bypass_ports)?;

        ensure!(self.core.replace_rules(&wire)?, "Core rejected the application rules");
        self.ids = plan.rules.iter().map(|rule| rule.id).collect();
        self.start_at(now)
    }

    fn start_at(&mut self, now: Instant) -> Result<()> {
        match self.state {
            EngineState::Running => Ok(()),
            EngineState::StopFailed => {
                bail!("ProxyBridge failed to stop cleanly; retry stop before starting again")
            }
            EngineState::Stopped | EngineState::PendingRecovery => {
                if let Some(core_state) = self.core.engine_state()?
                    && core_state != CORE_STATE_STOPPED
                {
                    self.state = EngineState::StopFailed;
                    self.running_since = None;
                    bail!("ProxyBridge core is not stopped (state={core_state}); retry stop before starting again");
                }
                match self.core.start() {
                    Ok(()) => {
                        self.state = EngineState::Running;
                        self.running_since = Some(now);
                        Ok(())
                    }
                    Err(error) => {
                        let rollback_incomplete = match self.core.engine_state()? {
                            Some(core_state) => core_state != CORE_STATE_STOPPED,
                            None => self.core.running().unwrap_or(false),
                        };
                        self.running_since = None;
                        if rollback_incomplete {
                            self.state = EngineState::StopFailed;
                            bail!("{error:#}; partial start rollback did not finish and requires stop retry");
                        }
                        self.state = EngineState::Stopped;
                        Err(error)
                    }
                }
            }
        }
    }

    fn snapshot_at(&mut self, now: Instant) -> Result<Vec<(u32, Counters)>> {
        match self.state {
            EngineState::StopFailed => {
                bail!("ProxyBridge failed to stop cleanly; retry stop before resuming")
            }
            EngineState::Stopped => bail!("ProxyBridge capture stopped"),
            EngineState::PendingRecovery => {
                let Some(retry_at) = self.next_recovery_at else {
                    bail!("ProxyBridge capture stopped repeatedly; automatic recovery limit reached");
                };
                if now < retry_at {
                    let wait_ms = retry_at.saturating_duration_since(now).as_millis();
                    bail!("ProxyBridge waiting {wait_ms} ms before automatic recovery retry");
                }
                self.next_recovery_at = None;
                self.start_at(now)?;
            }
            EngineState::Running => {
                let core_state = self.core.engine_state()?;
                if core_state == Some(CORE_STATE_STOP_FAILED) {
                    self.state = EngineState::StopFailed;
                    self.running_since = None;
                    bail!("ProxyBridge core entered STOP_FAILED; retry stop before resuming");
                }
                if !self.core.running()? {
                    self.running_since = None;
                    let attempt = self.recovery_attempts as usize;
                    // Confirm clean teardown of any residual workers before scheduling a restart.
                    self.stop_inner(false)?;
                    if let Some(&delay) = RECOVERY_BACKOFFS.get(attempt) {
                        self.recovery_attempts = (attempt + 1) as u32;
                        self.state = EngineState::PendingRecovery;
                        self.next_recovery_at = Some(now + delay);
                        bail!(
                            "ProxyBridge capture stopped unexpectedly; scheduled recovery retry {}/{} in {}s",
                            self.recovery_attempts,
                            RECOVERY_BACKOFFS.len(),
                            delay.as_secs()
                        );
                    }
                    self.state = EngineState::PendingRecovery;
                    self.next_recovery_at = None;
                    bail!("ProxyBridge capture stopped repeatedly; automatic recovery limit reached");
                }
                if self
                    .running_since
                    .is_some_and(|since| now.saturating_duration_since(since) >= RECOVERY_HEALTHY_RESET)
                {
                    self.recovery_attempts = 0;
                }
            }
        }

        ensure!(self.state == EngineState::Running, "ProxyBridge capture stopped");
        let mut counts = vec![Counters::default(); self.ids.len()];
        ensure!(
            self.core.stats(&self.ids, &mut counts)?,
            "Could not read ProxyBridge statistics"
        );
        Ok(self.ids.iter().copied().zip(counts).collect())
    }

    fn stop(&mut self) -> Result<()> {
        self.stop_inner(true)
    }

    fn stop_inner(&mut self, reset_recovery: bool) -> Result<()> {
        if self.state == EngineState::Stopped {
            let needs_recovery = matches!(self.core.engine_state_if_loaded(), Some(st) if st != CORE_STATE_STOPPED);
            if !needs_recovery {
                return Ok(());
            }
        }

        // Retryable from Running, PendingRecovery, and StopFailed: only transition to Stopped
        // after ProxyBridge confirms all workers have exited.
        let stop_ok = self.core.stop()?;
        let core_state = self.core.engine_state()?;
        let confirmed_stopped = match core_state {
            Some(st) => st == CORE_STATE_STOPPED,
            None => stop_ok,
        };
        self.running_since = None;
        if confirmed_stopped {
            self.state = EngineState::Stopped;
            if reset_recovery {
                self.recovery_attempts = 0;
                self.next_recovery_at = None;
            }
            Ok(())
        } else {
            self.state = EngineState::StopFailed;
            match core_state {
                Some(st) => bail!("Could not stop all ProxyBridge workers (core state={st})"),
                None => bail!("Could not stop all ProxyBridge workers"),
            }
        }
    }
}

#[derive(Default)]
pub struct Engine {
    inner: EngineCore<LiveCore>,
}

impl Engine {
    pub fn apply(&mut self, plan: Plan) -> Result<()> {
        self.inner.apply_at(plan, Instant::now())
    }

    pub fn snapshot(&mut self) -> Result<Vec<(u32, Counters)>> {
        self.inner.snapshot_at(Instant::now())
    }

    pub fn stop(&mut self) -> Result<()> {
        self.inner.stop()
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "tests assert by panicking")]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct FakeCoreState {
        core_state: i32,
        running: bool,
        start_fail_state: Option<i32>,
        stop_fail_budget: u32,
        start_calls: u32,
        stop_calls: u32,
        expose_engine_state: bool,
    }

    impl Default for FakeCoreState {
        fn default() -> Self {
            Self {
                core_state: CORE_STATE_STOPPED,
                running: false,
                start_fail_state: None,
                stop_fail_budget: 0,
                start_calls: 0,
                stop_calls: 0,
                expose_engine_state: true,
            }
        }
    }

    #[derive(Default)]
    struct FakeCore {
        st: RefCell<FakeCoreState>,
    }

    impl CoreOps for FakeCore {
        fn start(&self) -> Result<()> {
            let mut st = self.st.borrow_mut();
            st.start_calls += 1;
            if let Some(fail_state) = st.start_fail_state {
                st.core_state = fail_state;
                st.running = false;
                bail!("injected start failure");
            }
            if st.core_state != CORE_STATE_STOPPED {
                bail!("core refused start from state {}", st.core_state);
            }
            st.core_state = 2; // RUNNING
            st.running = true;
            Ok(())
        }

        fn stop(&self) -> Result<bool> {
            let mut st = self.st.borrow_mut();
            st.stop_calls += 1;
            if st.core_state == CORE_STATE_STOPPED {
                return Ok(false);
            }
            if st.stop_fail_budget > 0 {
                st.stop_fail_budget -= 1;
                st.core_state = CORE_STATE_STOP_FAILED;
                st.running = false;
                return Ok(false);
            }
            st.core_state = CORE_STATE_STOPPED;
            st.running = false;
            Ok(true)
        }

        fn running(&self) -> Result<bool> {
            Ok(self.st.borrow().running)
        }

        fn engine_state(&self) -> Result<Option<i32>> {
            let st = self.st.borrow();
            Ok(st.expose_engine_state.then_some(st.core_state))
        }

        fn engine_state_if_loaded(&self) -> Option<i32> {
            let st = self.st.borrow();
            st.expose_engine_state.then_some(st.core_state)
        }

        fn add_proxy(&self, _endpoint: &Endpoint, _user: &CStr, _password: &CStr) -> Result<u32> {
            Ok(1)
        }

        fn edit_proxy(&self, _id: u32, _endpoint: &Endpoint, _user: &CStr, _password: &CStr) -> Result<bool> {
            Ok(true)
        }

        fn set_local_bypass_ports(&self, _ports: &[u16]) -> Result<()> {
            Ok(())
        }

        fn replace_rules(&self, _wire: &[ApplicationRule]) -> Result<bool> {
            Ok(true)
        }

        fn stats(&self, ids: &[u32], out: &mut [Counters]) -> Result<bool> {
            for (slot, _) in out.iter_mut().zip(ids) {
                slot.sent = 42;
            }
            Ok(true)
        }
    }

    fn sample_plan(port: u16) -> Plan {
        Plan {
            endpoint: Some(Endpoint {
                port,
                user: String::new(),
                password: String::new(),
                send_domain_to_proxy: true,
            }),
            bypass_ports: vec![7897],
            rules: vec![EngineRule {
                id: 1,
                pattern: "app.exe".into(),
                target_hosts: "*".into(),
                target_ports: "*".into(),
                target_domains: "*".into(),
                protocol: Protocol::Both,
                action: Action::Proxy,
                enabled: true,
            }],
            fail_open: false,
            ready: true,
        }
    }

    #[test]
    fn failed_stop_retains_recoverable_state_and_allows_retry_until_stopped() {
        let mut engine = EngineCore::<FakeCore>::default();
        let t0 = Instant::now();
        engine.apply_at(sample_plan(7897), t0).expect("initial start");
        assert_eq!(engine.state, EngineState::Running);

        // First two Stop calls fail -> remains StopFailed and refuses start/apply/snapshot.
        engine.core.st.borrow_mut().stop_fail_budget = 2;
        assert!(engine.stop().is_err());
        assert_eq!(engine.state, EngineState::StopFailed);
        assert!(engine.start_at(t0).is_err());
        assert!(engine.apply_at(sample_plan(7897), t0).is_err());
        assert!(engine.snapshot_at(t0).is_err());
        assert_eq!(engine.core.st.borrow().start_calls, 1);

        // Second Stop call still fails -> stays StopFailed.
        assert!(engine.stop().is_err());
        assert_eq!(engine.state, EngineState::StopFailed);

        // Third Stop call succeeds -> transitions cleanly to Stopped and Start works again.
        assert!(engine.stop().is_ok());
        assert_eq!(engine.state, EngineState::Stopped);
        assert!(engine.stop().is_ok()); // idempotent
        assert!(engine.apply_at(sample_plan(7897), t0).is_ok());
        assert_eq!(engine.state, EngineState::Running);
        assert_eq!(engine.core.st.borrow().start_calls, 2);
    }

    #[test]
    fn partial_start_rollback_failure_blocks_restart_until_stop_recovers() {
        let mut engine = EngineCore::<FakeCore>::default();
        let t0 = Instant::now();

        // Start fails AND partial rollback timed out leaving core in STOP_FAILED.
        {
            let mut st = engine.core.st.borrow_mut();
            st.start_fail_state = Some(CORE_STATE_STOP_FAILED);
            st.stop_fail_budget = 1;
        }
        assert!(engine.apply_at(sample_plan(7897), t0).is_err());
        assert_eq!(engine.state, EngineState::StopFailed);

        // Refuses another Start while still in StopFailed.
        engine.core.st.borrow_mut().start_fail_state = None;
        let starts_before = engine.core.st.borrow().start_calls;
        assert!(engine.apply_at(sample_plan(7897), t0).is_err());
        assert_eq!(engine.core.st.borrow().start_calls, starts_before);

        // First Stop retry still fails; second Stop retry clears core to STOPPED.
        assert!(engine.stop().is_err());
        assert_eq!(engine.state, EngineState::StopFailed);
        assert!(engine.stop().is_ok());
        assert_eq!(engine.state, EngineState::Stopped);

        // Now Start succeeds cleanly.
        assert!(engine.apply_at(sample_plan(7897), t0).is_ok());
        assert_eq!(engine.state, EngineState::Running);
    }

    #[test]
    fn snapshot_recovery_uses_bounded_backoff_and_stops_thrashing() {
        let mut engine = EngineCore::<FakeCore>::default();
        let t0 = Instant::now();
        engine.apply_at(sample_plan(7897), t0).expect("start");
        assert_eq!(engine.core.st.borrow().start_calls, 1);

        // Simulate capture dropping unexpectedly 3 times -> bounded backoff [2s, 5s, 15s].
        let mut now = t0;
        for (idx, delay) in RECOVERY_BACKOFFS.iter().enumerate() {
            engine.core.st.borrow_mut().running = false;
            assert!(engine.snapshot_at(now).is_err());
            assert_eq!(engine.state, EngineState::PendingRecovery);
            assert_eq!(engine.recovery_attempts, (idx + 1) as u32);

            // Calling snapshot before backoff elapses does NOT restart.
            let starts = engine.core.st.borrow().start_calls;
            assert!(engine.snapshot_at(now + Duration::from_millis(500)).is_err());
            assert_eq!(engine.core.st.borrow().start_calls, starts);

            // Once backoff elapses, snapshot retries Start and resumes Running.
            now += *delay;
            let counts = engine.snapshot_at(now).expect("recovery retry succeeds");
            assert_eq!(engine.state, EngineState::Running);
            assert_eq!(counts[0].1.sent, 42);
            assert_eq!(engine.core.st.borrow().start_calls, starts + 1);
        }

        // 4th unexpected drop exhausts automatic recovery budget (no endless restart loop).
        engine.core.st.borrow_mut().running = false;
        assert!(engine.snapshot_at(now).is_err());
        assert_eq!(engine.state, EngineState::PendingRecovery);
        assert!(engine.next_recovery_at.is_none());
        let starts_at_cap = engine.core.st.borrow().start_calls;
        assert!(engine.snapshot_at(now + Duration::from_secs(60)).is_err());
        assert_eq!(engine.core.st.borrow().start_calls, starts_at_cap);
    }

    #[test]
    fn clean_start_failure_returns_to_stopped_when_rollback_succeeded() {
        let mut engine = EngineCore::<FakeCore>::default();
        let t0 = Instant::now();
        engine.core.st.borrow_mut().start_fail_state = Some(CORE_STATE_STOPPED);
        assert!(engine.apply_at(sample_plan(7897), t0).is_err());
        assert_eq!(engine.state, EngineState::Stopped);

        // Next start succeeds without needing Stop recovery.
        engine.core.st.borrow_mut().start_fail_state = None;
        assert!(engine.apply_at(sample_plan(7897), t0).is_ok());
        assert_eq!(engine.state, EngineState::Running);
    }
}
