mod engine;
mod maintenance;
mod model;
mod osd;
mod process;
mod transport;

use crate::{
    config::Config,
    core::handle::Handle,
    utils::{dirs, help},
};
use anyhow::{Context as _, Result, bail, ensure};
use clash_verge_logging::{Type, logging};
use engine::{Counters, Endpoint, Plan};
use model::{Action, RuleStats, Settings, Snapshot, Stored, View};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpStream,
    sync::{Mutex, Notify},
    time::{sleep, timeout},
};
use tokio_util::sync::CancellationToken;
use transport::{ChildProcess, Helper, StopFailureKind};

pub fn run_helper() -> Option<std::process::ExitCode> {
    maintenance::run_maintenance_cli().or_else(transport::run_helper)
}

// Calibrated to ProxyBridge_Stop() wait bounds while keeping interactive stop bounded.
const NORMAL_SHUTDOWN_BUDGET: Duration = Duration::from_secs(20);
const SESSION_ENDING_SHUTDOWN_BUDGET: Duration = Duration::from_millis(1500);
const PENDING_EXIT_TICK_WAIT: Duration = Duration::from_millis(200);
const TUN_CONFLICT_STOP_WAIT: Duration = Duration::from_secs(5);
const EXTERNAL_HELPER_POLL_INTERVAL: Duration = Duration::from_millis(100);

// Strict acyclic lock hierarchy across the entire module:
//   Config::lock_config_write -> HELPER -> PERSIST -> STATE -> (sync parking_lot locks)
// `STATE` is never held across IPC, process waits, or disk I/O so UI queries and tray reads
// stay non-blocking. `PERSIST` serializes every disk write so an older snapshot can never
// overwrite a newer configuration.
static HELPER: Mutex<HelperSlot> = Mutex::const_new(HelperSlot::new());
static PERSIST: Mutex<()> = Mutex::const_new(());
static STATE: Mutex<Option<Controller>> = Mutex::const_new(None);
static HELPER_ACTIVE: AtomicBool = AtomicBool::new(false);
static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);
static LIFECYCLE_CANCEL: parking_lot::Mutex<Option<CancellationToken>> = parking_lot::Mutex::new(None);
static MONITOR: MonitorLifecycle = MonitorLifecycle::new();

#[derive(Debug)]
pub(crate) enum ShutdownOutcome {
    Stopped,
    CoreStopFailed {
        detail: String,
        process_exited: bool,
        pid: Option<u32>,
    },
    IpcFailed {
        detail: String,
        process_exited: bool,
        pid: Option<u32>,
    },
    ProcessStillRunning {
        pid: Option<u32>,
        detail: String,
    },
    LockTimedOut {
        detail: String,
    },
}

impl ShutdownOutcome {
    pub(crate) const fn is_process_confirmed_exited(&self) -> bool {
        match self {
            Self::Stopped => true,
            Self::CoreStopFailed { process_exited, .. } | Self::IpcFailed { process_exited, .. } => *process_exited,
            Self::ProcessStillRunning { .. } | Self::LockTimedOut { .. } => false,
        }
    }

    pub(crate) fn describe(&self) -> String {
        match self {
            Self::Stopped => "Application proxy helper stopped cleanly".into(),
            Self::CoreStopFailed {
                detail,
                process_exited,
                pid,
            } => format!("ProxyBridge stop failed ({detail}); helper PID {pid:?} exited={process_exited}"),
            Self::IpcFailed {
                detail,
                process_exited,
                pid,
            } => {
                format!("Application proxy IPC shutdown failed ({detail}); helper PID {pid:?} exited={process_exited}")
            }
            Self::ProcessStillRunning { pid, detail } => {
                format!("Application proxy helper (PID {pid:?}) is still running: {detail}")
            }
            Self::LockTimedOut { detail } => {
                format!("Timed out waiting for application proxy lifecycle lock: {detail}")
            }
        }
    }
}

fn active_cancel_token() -> CancellationToken {
    let mut guard = LIFECYCLE_CANCEL.lock();
    if let Some(token) = guard.as_ref() {
        token.clone()
    } else {
        let token = CancellationToken::new();
        if SHUTDOWN_REQUESTED.load(Ordering::Acquire) {
            token.cancel();
        }
        *guard = Some(token.clone());
        token
    }
}

fn cancel_active_operations() {
    let mut guard = LIFECYCLE_CANCEL.lock();
    if let Some(token) = guard.as_ref() {
        token.cancel();
    } else {
        let token = CancellationToken::new();
        token.cancel();
        *guard = Some(token);
    }
}

fn reset_active_operations() {
    *LIFECYCLE_CANCEL.lock() = Some(CancellationToken::new());
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MonitorPhase {
    Stopped,
    Running { generation: u64, restart_requested: bool },
}

struct MonitorState {
    phase: MonitorPhase,
    next_generation: u64,
}

/// Single-lock state machine guaranteeing at most one live monitor task and zero lost
/// restarts across exit-cancellation races, while never auto-respawning after a panic.
struct MonitorLifecycle {
    state: parking_lot::Mutex<MonitorState>,
    wake: Notify,
}

impl MonitorLifecycle {
    const fn new() -> Self {
        Self {
            state: parking_lot::Mutex::new(MonitorState {
                phase: MonitorPhase::Stopped,
                next_generation: 0,
            }),
            wake: Notify::const_new(),
        }
    }

    fn request_start(&self, is_exiting: impl FnOnce() -> bool) -> Option<u64> {
        let mut guard = self.state.lock();
        if is_exiting() {
            return None;
        }
        match &mut guard.phase {
            MonitorPhase::Stopped => {
                guard.next_generation = guard.next_generation.wrapping_add(1).max(1);
                let generation = guard.next_generation;
                guard.phase = MonitorPhase::Running {
                    generation,
                    restart_requested: false,
                };
                Some(generation)
            }
            MonitorPhase::Running { restart_requested, .. } => {
                *restart_requested = true;
                drop(guard);
                self.wake.notify_one();
                None
            }
        }
    }

    /// Atomically checks `is_exiting()` under the state lock so a concurrent `request_start`
    /// after exit cancellation cannot be clobbered by a stopping monitor.
    fn should_exit_loop(&self, my_generation: u64, is_exiting: impl FnOnce() -> bool) -> bool {
        let mut guard = self.state.lock();
        if !is_exiting() {
            if let MonitorPhase::Running {
                generation,
                restart_requested,
            } = &mut guard.phase
                && *generation == my_generation
            {
                *restart_requested = false;
            }
            return false;
        }
        if let MonitorPhase::Running {
            generation,
            restart_requested,
        } = &mut guard.phase
            && *generation == my_generation
        {
            *restart_requested = false;
        }
        drop(guard);
        true
    }

    /// Called when a monitor task drops (normal exit or panic). Returns `Some(new_gen)` only
    /// if a non-panicking task exited while a recovery `request_start` had arrived after exit
    /// cancellation.
    fn finish_task(&self, my_generation: u64, panicked: bool, is_exiting: impl FnOnce() -> bool) -> Option<u64> {
        let mut guard = self.state.lock();
        let restart_requested = match guard.phase {
            MonitorPhase::Running {
                generation,
                restart_requested,
            } if generation == my_generation => restart_requested,
            _ => return None,
        };
        guard.phase = MonitorPhase::Stopped;
        if panicked || !restart_requested || is_exiting() {
            return None;
        }
        guard.next_generation = guard.next_generation.wrapping_add(1).max(1);
        let generation = guard.next_generation;
        guard.phase = MonitorPhase::Running {
            generation,
            restart_requested: false,
        };
        drop(guard);
        Some(generation)
    }

    fn wake(&self) {
        self.wake.notify_one();
    }
}

struct HelperSlot {
    helper: Option<Helper>,
    applied: Option<Plan>,
    probe: Option<(Option<Endpoint>, Instant, bool)>,
    pending_exit: Option<ChildProcess>,
    helper_epoch: u64,
    sample_seq: u64,
}

impl HelperSlot {
    const fn new() -> Self {
        Self {
            helper: None,
            applied: None,
            probe: None,
            pending_exit: None,
            helper_epoch: 0,
            sample_seq: 0,
        }
    }

    const fn is_active(&self) -> bool {
        self.helper.is_some() || self.pending_exit.is_some()
    }

    fn sync_active_flag(&self) {
        HELPER_ACTIVE.store(self.is_active(), Ordering::Release);
    }

    fn next_sample_seq(&mut self) -> (u64, u64) {
        self.sample_seq = self.sample_seq.wrapping_add(1).max(1);
        (self.helper_epoch, self.sample_seq)
    }

    async fn reclaim_pending_exit(&mut self, wait: Duration) -> Result<()> {
        let Some(process) = self.pending_exit.take() else {
            self.sync_active_flag();
            return Ok(());
        };
        match process.wait_exit(wait).await {
            Ok(true) => {
                self.sync_active_flag();
                Ok(())
            }
            Ok(false) => {
                let pid = process.pid();
                self.pending_exit = Some(process);
                self.sync_active_flag();
                bail!("Previous application proxy helper (PID {pid}) has not exited yet")
            }
            Err(error) => {
                self.pending_exit = Some(process);
                self.sync_active_flag();
                Err(error)
            }
        }
    }

    async fn stop_current_until(&mut self, deadline: Instant) -> ShutdownOutcome {
        self.applied = None;
        self.probe = None;

        if let Some(helper) = self.helper.take() {
            let outcome = helper.stop_until(deadline).await;
            if let Some(process) = outcome.unexited_process {
                self.pending_exit = Some(process);
            }
            self.sync_active_flag();
            if let Some(error) = outcome.error {
                logging!(
                    warn,
                    Type::System,
                    "Application proxy helper stop error (exited={}): {error:#}",
                    outcome.process_exited
                );
                let detail = format!("{error:#}");
                return match outcome.failure_kind {
                    Some(StopFailureKind::CoreStopFailed) => ShutdownOutcome::CoreStopFailed {
                        detail,
                        process_exited: outcome.process_exited,
                        pid: outcome.pid,
                    },
                    Some(StopFailureKind::IpcFailed) => ShutdownOutcome::IpcFailed {
                        detail,
                        process_exited: outcome.process_exited,
                        pid: outcome.pid,
                    },
                    Some(StopFailureKind::ExitTimeout) | None => {
                        if outcome.process_exited {
                            ShutdownOutcome::Stopped
                        } else {
                            ShutdownOutcome::ProcessStillRunning {
                                pid: outcome.pid,
                                detail,
                            }
                        }
                    }
                };
            }
            return ShutdownOutcome::Stopped;
        }

        if let Some(pid) = self.pending_exit.as_ref().map(ChildProcess::pid) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if let Err(error) = self.reclaim_pending_exit(remaining).await {
                return ShutdownOutcome::ProcessStillRunning {
                    pid: Some(pid),
                    detail: format!("{error:#}"),
                };
            }
        }

        self.sync_active_flag();
        ShutdownOutcome::Stopped
    }
}

#[derive(Default)]
struct Controller {
    stored: Stored,
    snapshot: Snapshot,
    previous: BTreeMap<u32, Counters>,
    sampled_at: Option<Instant>,
    saved_at: Option<Instant>,
    node_checked_at: Option<Instant>,
    system_proxy_checked_at: Option<Instant>,
    attempted: bool,
    revision: u64,
    persisted_revision: u64,
    last_sample_epoch: u64,
    last_sample_seq: u64,
}

fn settings_path() -> Result<PathBuf> {
    Ok(dirs::app_home_dir()?.join("application-proxy.json"))
}

async fn load(state: &mut Option<Controller>) -> Result<&mut Controller> {
    if state.is_none() {
        let stored: Stored = match tokio::fs::read(settings_path()?).await {
            Ok(bytes) => serde_json::from_slice(&bytes).context("Reading application proxy configuration")?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Stored::default(),
            Err(error) => return Err(error).context("Reading application proxy configuration"),
        };
        let rules = stored
            .totals
            .iter()
            .map(|(&id, totals)| {
                (
                    id,
                    RuleStats {
                        upload_total: totals.sent,
                        download_total: totals.received,
                        ..RuleStats::default()
                    },
                )
            })
            .collect();
        *state = Some(Controller {
            stored,
            snapshot: Snapshot {
                rules,
                ..Snapshot::default()
            },
            ..Controller::default()
        });
    }
    state.as_mut().context("Application proxy configuration is unavailable")
}

async fn write_stored_file(stored: &Stored) -> Result<()> {
    let path = settings_path()?;
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    help::save_yaml_str(&path, &serde_json::to_string_pretty(stored)?, None).await
}

async fn persist_latest_with_writer<W, Fut>(
    persist_lock: &Mutex<()>,
    state_lock: &Mutex<Option<Controller>>,
    force: bool,
    mut write_fn: W,
) -> Result<()>
where
    W: FnMut(Stored) -> Fut,
    Fut: Future<Output = Result<()>>,
{
    let _persist_guard = persist_lock.lock().await;
    loop {
        let next = {
            let mut guard = state_lock.lock().await;
            let state = load(&mut guard).await?;
            let snapshot = state
                .needs_persist(force)
                .then(|| (state.revision, state.stored.clone()));
            drop(guard);
            snapshot
        };
        let Some((rev, stored)) = next else {
            return Ok(());
        };
        write_fn(stored).await?;
        let keep_flushing = {
            let mut guard = state_lock.lock().await;
            let more = if let Some(state) = guard.as_mut() {
                state.persisted_revision = state.persisted_revision.max(rev);
                state.saved_at = Some(Instant::now());
                force && state.revision > state.persisted_revision
            } else {
                false
            };
            drop(guard);
            more
        };
        if !keep_flushing {
            return Ok(());
        }
    }
}

async fn persist_totals_if_needed(force: bool) -> Result<()> {
    persist_latest_with_writer(&PERSIST, &STATE, force, |stored| async move {
        write_stored_file(&stored).await
    })
    .await
}

async fn tun_active() -> bool {
    Config::verge().await.data_arc().enable_tun_mode.unwrap_or(false)
        || Config::runtime()
            .await
            .data_arc()
            .config
            .as_ref()
            .and_then(|config| config.get("tun"))
            .and_then(|tun| tun.get("enable"))
            .and_then(serde_yaml_ng::Value::as_bool)
            .unwrap_or(false)
}

async fn wait_for_external_helper_exit(deadline: Instant) -> bool {
    loop {
        if !transport::external_helper_alive() {
            return true;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        sleep(remaining.min(EXTERNAL_HELPER_POLL_INTERVAL)).await;
    }
}

/// Checks both configured enabled state and live WinDivert/Helper residency so enabling TUN
/// immediately after disabling application proxy cannot overlap with a still-stopping helper.
pub(crate) async fn ensure_no_tun_conflict() -> Result<()> {
    let enabled = {
        let guard = STATE.lock().await;
        guard.as_ref().is_some_and(|state| state.stored.settings.enabled)
    };
    ensure!(!enabled, "Turn off application proxy before enabling TUN");

    if !HELPER_ACTIVE.load(Ordering::Acquire) && !transport::external_helper_alive() {
        return Ok(());
    }

    MONITOR.wake();
    let deadline = Instant::now() + TUN_CONFLICT_STOP_WAIT;
    let remaining = deadline.saturating_duration_since(Instant::now());
    let Ok(mut slot) = timeout(remaining, HELPER.lock()).await else {
        bail!("Application proxy helper is still stopping; wait for it to exit before enabling TUN");
    };
    if slot.is_active() {
        let outcome = slot.stop_current_until(deadline).await;
        if !outcome.is_process_confirmed_exited() {
            bail!(
                "Application proxy helper is still stopping ({}); wait for it to exit before enabling TUN",
                outcome.describe()
            );
        }
    }
    drop(slot);
    if !wait_for_external_helper_exit(deadline).await {
        bail!("An external application proxy helper is still running; wait for it to exit before enabling TUN");
    }
    Ok(())
}

async fn endpoint_and_mode(send_domain_to_proxy: bool) -> (Option<Endpoint>, Vec<u16>, bool) {
    let runtime = Config::runtime().await.data_arc();
    let config = runtime.config.as_ref();
    let global = config
        .and_then(|config| config.get("mode"))
        .and_then(serde_yaml_ng::Value::as_str)
        .is_some_and(|mode| mode.eq_ignore_ascii_case("global"));
    let Some(config) = config else {
        return (None, Vec::new(), global);
    };
    let bypass_ports: Vec<u16> = ["mixed-port", "socks-port", "port", "redir-port", "tproxy-port"]
        .iter()
        .filter_map(|key| config.get(*key)?.as_u64().and_then(|port| u16::try_from(port).ok()))
        .filter(|port| *port != 0)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let port = ["socks-port", "mixed-port"]
        .iter()
        .filter_map(|key| config.get(*key)?.as_u64().and_then(|port| u16::try_from(port).ok()))
        .find(|port| *port != 0);
    let endpoint = port.map(|port| {
        let credentials = config
            .get("authentication")
            .and_then(serde_yaml_ng::Value::as_sequence)
            .and_then(|entries| {
                entries
                    .iter()
                    .filter_map(serde_yaml_ng::Value::as_str)
                    .find_map(|entry| {
                        let (user, password) = entry.split_once(':')?;
                        (user.len() <= 255 && password.len() <= 255 && !user.is_empty()).then_some((user, password))
                    })
            });
        let (user, password) = credentials.unwrap_or_default();
        Endpoint {
            port,
            user: user.into(),
            password: password.into(),
            send_domain_to_proxy,
        }
    });
    (endpoint, bypass_ports, global)
}

async fn socks_ready(endpoint: &Endpoint) -> Result<bool> {
    let mut stream = TcpStream::connect(("127.0.0.1", endpoint.port)).await?;
    let greeting: &[u8] = if endpoint.user.is_empty() {
        &[5, 1, 0]
    } else {
        &[5, 2, 0, 2]
    };
    stream.write_all(greeting).await?;
    let mut answer = [0; 2];
    stream.read_exact(&mut answer).await?;
    if answer == [5, 0] {
        return Ok(true);
    }
    if answer != [5, 2] || endpoint.user.is_empty() {
        return Ok(false);
    }
    let mut login = vec![1, endpoint.user.len() as u8];
    login.extend(endpoint.user.as_bytes());
    login.push(endpoint.password.len() as u8);
    login.extend(endpoint.password.as_bytes());
    stream.write_all(&login).await?;
    stream.read_exact(&mut answer).await?;
    Ok(answer == [1, 0])
}

fn rate(bytes: u64, elapsed: Duration) -> u64 {
    (u128::from(bytes) * 1000)
        .checked_div(elapsed.as_millis())
        .map_or(0, |value| u64::try_from(value).unwrap_or(u64::MAX))
}

async fn query_global_node() -> (Option<String>, Option<u16>) {
    let Ok(Ok(data)) = timeout(Duration::from_secs(1), Handle::mihomo().get_proxies()).await else {
        return (None, None);
    };
    let mut name = "GLOBAL";
    for _ in 0..16 {
        let Some(proxy) = data.proxies.get(name) else { break };
        if matches!(proxy.proxy_type, tauri_plugin_mihomo::models::ProxyType::LoadBalance) {
            break;
        }
        if let Some(selected) = proxy.now.as_deref().filter(|value| !value.is_empty() && *value != name) {
            name = selected;
        } else if proxy.all.is_none() && name != "GLOBAL" {
            let delay = proxy
                .history
                .last()
                .map(|entry| entry.delay)
                .filter(|delay| *delay != 0);
            return (Some(name.to_owned()), delay);
        } else {
            break;
        }
    }
    (None, None)
}

struct SampleBoundary {
    epoch: u64,
    seq: u64,
    counts: Vec<(u32, Counters)>,
}

const fn counter_delta(current: u64, previous: u64) -> u64 {
    if current >= previous {
        current - previous
    } else {
        // ProxyBridge reset its internal counters (e.g. after endpoint change restart).
        current
    }
}

impl Controller {
    fn view(&self) -> View {
        View {
            settings: self.stored.settings.clone(),
            stats: self.snapshot.clone(),
        }
    }

    fn bump_revision(&mut self) -> u64 {
        self.revision = self.revision.wrapping_add(1).max(1);
        self.revision
    }

    const fn is_dirty(&self) -> bool {
        self.revision > self.persisted_revision
    }

    fn mark_stopped(&mut self) {
        self.previous.clear();
        self.sampled_at = None;
        self.snapshot.running = false;
        self.snapshot.endpoint_ready = false;
        self.snapshot.node = None;
        self.snapshot.node_delay = None;
        for stat in self.snapshot.rules.values_mut() {
            stat.upload_rate = 0;
            stat.download_rate = 0;
            stat.active = 0;
        }
    }

    fn apply_sample(&mut self, epoch: u64, seq: u64, counts: Vec<(u32, Counters)>) -> bool {
        if epoch < self.last_sample_epoch || (epoch == self.last_sample_epoch && seq <= self.last_sample_seq) {
            return false;
        }
        if epoch > self.last_sample_epoch {
            self.previous.clear();
            self.sampled_at = None;
        }
        self.last_sample_epoch = epoch;
        self.last_sample_seq = seq;

        let active_ids: BTreeSet<u32> = self.stored.settings.rules.iter().map(|rule| rule.id).collect();
        self.previous.retain(|id, _| active_ids.contains(id));

        let instant = Instant::now();
        let elapsed = self
            .sampled_at
            .replace(instant)
            .map(|before| instant.duration_since(before));
        let mut changed_totals = false;
        for (id, count) in counts {
            if !active_ids.contains(&id) {
                continue;
            }
            let prev = self.previous.insert(id, count).unwrap_or_default();
            let sent = counter_delta(count.sent, prev.sent);
            let received = counter_delta(count.received, prev.received);
            let totals = self.stored.totals.entry(id).or_default();
            let stat: &mut RuleStats = self.snapshot.rules.entry(id).or_default();
            totals.sent = totals.sent.saturating_add(sent);
            totals.received = totals.received.saturating_add(received);
            stat.upload_total = totals.sent;
            stat.download_total = totals.received;
            stat.session_upload = stat.session_upload.saturating_add(sent);
            stat.session_download = stat.session_download.saturating_add(received);
            stat.upload_rate = elapsed.map_or(0, |period| rate(sent, period));
            stat.download_rate = elapsed.map_or(0, |period| rate(received, period));
            stat.active = count.active;
            stat.failures = stat.failures.saturating_add(counter_delta(count.failed, prev.failed));
            let established = counter_delta(count.established, prev.established);
            if let Some(mean) = counter_delta(count.connect_ms, prev.connect_ms).checked_div(established) {
                stat.connection_delay = Some(stat.connection_delay.map_or(mean, |old| (old * 3 + mean) / 4));
            }
            changed_totals |= sent != 0 || received != 0;
        }
        if changed_totals {
            self.bump_revision();
        }
        true
    }

    /// Resets totals at an exact `(epoch, seq)` boundary so any earlier sample is rejected
    /// and bytes already transferred before the reset are absorbed into `previous`.
    fn reset_totals_at_boundary(&mut self, boundary: Option<SampleBoundary>) {
        let active_ids: BTreeSet<u32> = self.stored.settings.rules.iter().map(|rule| rule.id).collect();
        if let Some(SampleBoundary { epoch, seq, counts }) = boundary
            && (epoch > self.last_sample_epoch || (epoch == self.last_sample_epoch && seq > self.last_sample_seq))
        {
            if epoch > self.last_sample_epoch {
                self.previous.clear();
            }
            self.last_sample_epoch = epoch;
            self.last_sample_seq = seq;
            self.previous.retain(|id, _| active_ids.contains(id));
            for (id, count) in counts {
                if active_ids.contains(&id) {
                    self.previous.insert(id, count);
                }
            }
            self.sampled_at = Some(Instant::now());
        }
        self.stored.totals.clear();
        self.snapshot.rules.retain(|id, _| active_ids.contains(id));
        for stat in self.snapshot.rules.values_mut() {
            stat.upload_total = 0;
            stat.download_total = 0;
            stat.session_upload = 0;
            stat.session_download = 0;
        }
        self.bump_revision();
    }

    fn needs_persist(&self, force: bool) -> bool {
        self.is_dirty()
            && (force
                || self
                    .saved_at
                    .is_none_or(|instant| instant.elapsed() >= Duration::from_secs(15)))
    }
}

fn has_active_proxy_rules(settings: &Settings) -> bool {
    settings
        .rules
        .iter()
        .any(|rule| rule.enabled && rule.action != Action::Direct)
}

fn is_shutdown_or_exiting() -> bool {
    Handle::global().is_exiting() || SHUTDOWN_REQUESTED.load(Ordering::Acquire)
}

async fn refresh_system_proxy_status() {
    let sysproxy_enabled = Config::verge().await.data_arc().enable_system_proxy.unwrap_or(false)
        || sysproxy::Sysproxy::get_system_proxy().is_ok_and(|proxy| proxy.enable)
        || sysproxy::Autoproxy::get_auto_proxy().is_ok_and(|proxy| proxy.enable);
    let mut guard = STATE.lock().await;
    if let Some(state) = guard.as_mut() {
        state.snapshot.system_proxy = sysproxy_enabled;
    }
    drop(guard);
}

async fn stop_when_inactive(slot: &mut HelperSlot) {
    if is_shutdown_or_exiting() {
        return;
    }
    let cancel = active_cancel_token();
    if let Some(helper) = slot.helper.as_mut()
        && helper.is_pipe_healthy()
        && let Ok(counts) = helper.sample(&cancel).await
    {
        let (epoch, seq) = slot.next_sample_seq();
        let mut guard = STATE.lock().await;
        if let Some(state) = guard.as_mut() {
            state.apply_sample(epoch, seq, counts);
        }
        drop(guard);
    }
    if is_shutdown_or_exiting() {
        return;
    }
    let outcome = slot.stop_current_until(Instant::now() + NORMAL_SHUTDOWN_BUDGET).await;
    let error_text = (!matches!(outcome, ShutdownOutcome::Stopped)).then(|| outcome.describe());
    let mut guard = STATE.lock().await;
    if let Some(state) = guard.as_mut() {
        state.mark_stopped();
        state.attempted = false;
        state.snapshot.error = error_text;
        osd::publish(&state.stored.settings, &state.snapshot);
    }
    drop(guard);
    if let Err(error) = persist_totals_if_needed(false).await {
        let mut guard = STATE.lock().await;
        if let Some(state) = guard.as_mut() {
            state.snapshot.error = Some(format!("{error:#}"));
        }
        drop(guard);
    }
}

async fn tick_active_helper(slot: &mut HelperSlot, attempted: bool) -> Result<(bool, bool)> {
    let cancel = active_cancel_token();
    if slot.helper.as_ref().is_some_and(Helper::has_exited) {
        let _ = slot
            .stop_current_until(Instant::now() + Duration::from_millis(500))
            .await;
        bail!("Application proxy helper exited unexpectedly");
    }

    if slot.helper.is_none() && !attempted {
        slot.reclaim_pending_exit(PENDING_EXIT_TICK_WAIT).await?;
        ensure!(
            !is_shutdown_or_exiting(),
            "Application is shutting down; refusing to start application proxy helper"
        );
        ensure!(
            !maintenance::is_current_install_maintenance_paused(),
            "Application proxy is paused while installation or uninstallation is in progress"
        );
        maintenance::check_current_install_pending_reboot_guard()?;
        {
            let mut guard = STATE.lock().await;
            if let Some(state) = guard.as_mut() {
                state.attempted = true;
            }
            drop(guard);
        }
        HELPER_ACTIVE.store(true, Ordering::Release);
        match Helper::start(&cancel).await {
            Ok(helper) => {
                slot.helper_epoch = slot.helper_epoch.wrapping_add(1).max(1);
                slot.sample_seq = 0;
                slot.helper = Some(helper);
                slot.sync_active_flag();
            }
            Err((error, unexited)) => {
                if let Some(process) = unexited {
                    slot.pending_exit = Some(process);
                }
                slot.sync_active_flag();
                return Err(error);
            }
        }
    }

    if slot.helper.is_none() {
        return Ok((false, false));
    }

    // Re-read the freshest settings AFTER any potentially slow helper startup so stale rules
    // or a disabled toggle saved concurrently are never applied.
    let settings = {
        let guard = STATE.lock().await;
        guard.as_ref().map(|state| state.stored.settings.clone())
    };
    let Some(settings) = settings else {
        return Ok((false, false));
    };
    if is_shutdown_or_exiting() {
        return Ok((false, false));
    }
    if !settings.enabled
        || !has_active_proxy_rules(&settings)
        || tun_active().await
        || maintenance::is_current_install_maintenance_paused()
    {
        stop_when_inactive(slot).await;
        return Ok((false, false));
    }

    let (endpoint, bypass_ports, global) = endpoint_and_mode(settings.send_domain_to_proxy).await;
    if slot
        .probe
        .as_ref()
        .is_none_or(|(last, time, _)| last != &endpoint || time.elapsed() >= Duration::from_secs(3))
    {
        let ready = if let Some(endpoint) = &endpoint {
            matches!(
                timeout(Duration::from_millis(450), socks_ready(endpoint)).await,
                Ok(Ok(true))
            )
        } else {
            false
        };
        slot.probe = Some((endpoint.clone(), Instant::now(), ready));
    }
    let ready = slot.probe.as_ref().is_some_and(|(_, _, ready)| *ready);

    // Re-check latest settings right before `apply` to avoid applying superseded rules.
    let latest_settings = {
        let guard = STATE.lock().await;
        guard.as_ref().map(|state| state.stored.settings.clone())
    };
    let Some(latest_settings) = latest_settings else {
        return Ok((false, false));
    };
    if is_shutdown_or_exiting() {
        return Ok((false, false));
    }
    if !latest_settings.enabled || !has_active_proxy_rules(&latest_settings) {
        stop_when_inactive(slot).await;
        return Ok((false, false));
    }

    let plan = Plan {
        endpoint,
        bypass_ports,
        rules: latest_settings.rules.iter().map(engine::EngineRule::from).collect(),
        fail_open: latest_settings.fail_open,
        ready,
    };
    if slot.applied.as_ref() != Some(&plan) {
        let Some(helper) = slot.helper.as_mut() else {
            return Ok((false, false));
        };
        helper.apply(plan.clone(), &cancel).await?;
        slot.applied = Some(plan);
    }
    let counts = {
        let Some(helper) = slot.helper.as_mut() else {
            return Ok((false, false));
        };
        helper.sample(&cancel).await?
    };
    let (epoch, seq) = slot.next_sample_seq();
    {
        let mut guard = STATE.lock().await;
        if let Some(state) = guard.as_mut() {
            state.apply_sample(epoch, seq, counts);
            state.snapshot.running = true;
            state.snapshot.endpoint_ready = ready;
            state.snapshot.error = None;
        }
        drop(guard);
    }
    Ok((true, global && ready))
}

async fn refresh_global_node_if_due(check_global_node: bool) {
    let should_query_node = {
        let mut guard = STATE.lock().await;
        let query = if let Some(state) = guard.as_mut() {
            if !check_global_node {
                state.snapshot.node = None;
                state.snapshot.node_delay = None;
                false
            } else if state
                .node_checked_at
                .is_none_or(|instant| instant.elapsed() >= Duration::from_secs(10))
            {
                state.node_checked_at = Some(Instant::now());
                true
            } else {
                false
            }
        } else {
            false
        };
        drop(guard);
        query
    };
    if should_query_node {
        let (node, delay) = query_global_node().await;
        let mut guard = STATE.lock().await;
        if let Some(state) = guard.as_mut() {
            state.snapshot.node = node;
            state.snapshot.node_delay = delay;
        }
        drop(guard);
    }
}

async fn run_tick(slot: &mut HelperSlot) -> u64 {
    let tun_conflict = tun_active().await;

    let (settings, check_sysproxy, attempted) = {
        let mut guard = STATE.lock().await;
        let Ok(state) = load(&mut guard).await else {
            return 2000;
        };
        state.snapshot.tun_conflict = tun_conflict;
        let check_sysproxy = state
            .system_proxy_checked_at
            .is_none_or(|time| time.elapsed() >= Duration::from_secs(3));
        if check_sysproxy {
            state.system_proxy_checked_at = Some(Instant::now());
        }
        let values = (state.stored.settings.clone(), check_sysproxy, state.attempted);
        drop(guard);
        values
    };

    if check_sysproxy {
        refresh_system_proxy_status().await;
    }

    if is_shutdown_or_exiting() {
        return 1000;
    }

    if !settings.enabled
        || !has_active_proxy_rules(&settings)
        || tun_conflict
        || maintenance::is_current_install_maintenance_paused()
    {
        stop_when_inactive(slot).await;
        return 1000;
    }

    match tick_active_helper(slot, attempted).await {
        Ok((true, check_global_node)) => refresh_global_node_if_due(check_global_node).await,
        Ok((false, _)) => {}
        Err(error) => {
            let mut error_text = format!("{error:#}");
            // Skip prolonged stop wait when a shutdown is already taking over.
            if !is_shutdown_or_exiting() {
                let outcome = slot.stop_current_until(Instant::now() + NORMAL_SHUTDOWN_BUDGET).await;
                if !matches!(outcome, ShutdownOutcome::Stopped) {
                    error_text = format!("{error_text}; cleanup failed: {}", outcome.describe());
                }
            }
            let mut guard = STATE.lock().await;
            if let Some(state) = guard.as_mut() {
                state.mark_stopped();
                state.snapshot.error = Some(error_text);
            }
            drop(guard);
        }
    }

    if let Err(error) = persist_totals_if_needed(false).await {
        let mut guard = STATE.lock().await;
        if let Some(state) = guard.as_mut() {
            state.snapshot.error = Some(format!("{error:#}"));
        }
        drop(guard);
    }

    {
        let guard = STATE.lock().await;
        let interval = if let Some(state) = guard.as_ref() {
            osd::publish(&state.stored.settings, &state.snapshot);
            if state.stored.settings.enabled {
                state.stored.settings.overlay.refresh_ms
            } else {
                1000
            }
        } else {
            2000
        };
        drop(guard);
        interval
    }
}

fn normalize_filter(value: &str) -> Result<String> {
    let trimmed = value.trim();
    ensure!(
        trimmed.len() < 65536 && !trimmed.contains('\0'),
        "Invalid application rule filter"
    );
    Ok(if trimmed.is_empty() {
        "*".into()
    } else {
        trimmed.to_owned()
    })
}

fn validate(settings: &mut Settings, last_id: &mut u32) -> Result<()> {
    let mut ids = BTreeSet::new();
    let mut seen_keys = BTreeSet::new();
    let mut unique = Vec::with_capacity(settings.rules.len());
    for mut rule in std::mem::take(&mut settings.rules) {
        rule.pattern = rule.pattern.trim().replace('/', "\\");
        ensure!(
            !rule.pattern.is_empty() && rule.pattern.len() < 24576 && !rule.pattern.contains('\0'),
            "Invalid executable match"
        );
        rule.target_hosts = normalize_filter(&rule.target_hosts)?;
        rule.target_ports = normalize_filter(&rule.target_ports)?;
        rule.target_domains = normalize_filter(&rule.target_domains)?;
        ensure!(
            !rule.name.trim().is_empty() && rule.name.len() <= 256,
            "Invalid application display name"
        );
        let dedup_key = (
            rule.pattern.to_lowercase(),
            rule.target_hosts.to_lowercase(),
            rule.target_ports.to_lowercase(),
            rule.target_domains.to_lowercase(),
            rule.protocol,
        );
        if !seen_keys.insert(dedup_key) {
            continue;
        }
        if rule.id == 0 {
            *last_id = last_id.checked_add(1).context("Application rule ID exhausted")?;
            rule.id = *last_id;
        }
        ensure!(
            rule.id <= 65535 && ids.insert(rule.id),
            "Invalid or duplicate application rule ID"
        );
        *last_id = (*last_id).max(rule.id);
        unique.push(rule);
    }
    ensure!(unique.len() <= 256, "A maximum of 256 application rules is supported");
    settings.rules = unique;
    let overlay = &settings.overlay;
    ensure!(
        [250, 500, 1000, 2000].contains(&overlay.refresh_ms),
        "Invalid rate refresh interval"
    );
    ensure!(
        (8..=48).contains(&overlay.font_size) && (50..=300).contains(&overlay.scale_percent),
        "Invalid overlay font size or scale"
    );
    Ok(())
}

pub async fn view() -> Result<Value> {
    let view = {
        let mut guard = STATE.lock().await;
        let state = load(&mut guard).await?;
        let mut view = state.view();
        for (&id, totals) in &state.stored.totals {
            let stats = view.stats.rules.entry(id).or_default();
            stats.upload_total = totals.sent;
            stats.download_total = totals.received;
        }
        drop(guard);
        view
    };
    Ok(serde_json::to_value(view)?)
}

async fn commit_state_change_with_writer<F, W, Fut>(
    persist_lock: &Mutex<()>,
    state_lock: &Mutex<Option<Controller>>,
    prepare: F,
    write_fn: W,
) -> Result<()>
where
    F: FnOnce(&Controller) -> Result<Stored>,
    W: FnOnce(Stored) -> Fut,
    Fut: Future<Output = Result<()>>,
{
    let _persist_guard = persist_lock.lock().await;
    let (base_rev, next_stored) = {
        let mut guard = state_lock.lock().await;
        let state = load(&mut guard).await?;
        let base_rev = state.revision;
        let next_stored = prepare(state)?;
        drop(guard);
        (base_rev, next_stored)
    };
    write_fn(next_stored.clone()).await?;
    let mut guard = state_lock.lock().await;
    if let Some(state) = guard.as_mut() {
        let concurrent_traffic = state.revision != base_rev;
        let active_ids: BTreeSet<u32> = next_stored.settings.rules.iter().map(|rule| rule.id).collect();
        state.stored.settings = next_stored.settings;
        state.stored.last_id = next_stored.last_id;
        state.stored.totals.retain(|id, _| active_ids.contains(id));
        state.snapshot.rules.retain(|id, _| active_ids.contains(id));
        state.previous.retain(|id, _| active_ids.contains(id));
        let rev = state.bump_revision();
        if !concurrent_traffic {
            state.persisted_revision = state.persisted_revision.max(rev);
        }
        state.saved_at = Some(Instant::now());
    }
    drop(guard);
    Ok(())
}

pub async fn save_settings(settings: Value) -> Result<Value> {
    let settings: Settings = serde_json::from_value(settings)?;
    {
        let _configuration = Config::lock_config_write().await;
        ensure!(
            !settings.enabled || !tun_active().await,
            "Turn off TUN before enabling application proxy"
        );
        commit_state_change_with_writer(
            &PERSIST,
            &STATE,
            |state| {
                let mut validated = settings;
                let mut next_last_id = state.stored.last_id;
                validate(&mut validated, &mut next_last_id)?;
                let mut totals = state.stored.totals.clone();
                totals.retain(|id, _| validated.rules.iter().any(|rule| rule.id == *id));
                Ok(Stored {
                    settings: validated,
                    last_id: next_last_id,
                    totals,
                })
            },
            |stored| async move { write_stored_file(&stored).await },
        )
        .await?;
        {
            let mut guard = STATE.lock().await;
            if let Some(state) = guard.as_mut() {
                state.attempted = false;
                osd::publish(&state.stored.settings, &state.snapshot);
            }
            drop(guard);
        }
    }
    start_monitor();
    let _ = crate::core::tray::Tray::global().update_menu().await;
    view().await
}

pub(crate) async fn tray_switches() -> (bool, bool, bool) {
    let mut guard = STATE.lock().await;
    load(&mut guard).await.map_or((false, false, false), |state| {
        let settings = &state.stored.settings;
        (settings.enabled, settings.overlay.global, settings.overlay.windows)
    })
}

pub(crate) enum TraySwitch {
    Proxy,
    GlobalOverlay,
    WindowOverlay,
}

pub(crate) async fn toggle_tray(switch: TraySwitch) -> Result<()> {
    {
        let _configuration = Config::lock_config_write().await;
        if matches!(switch, TraySwitch::Proxy) {
            let currently_enabled = {
                let mut guard = STATE.lock().await;
                let state = load(&mut guard).await?;
                let enabled = state.stored.settings.enabled;
                drop(guard);
                enabled
            };
            if !currently_enabled {
                ensure!(!tun_active().await, "Turn off TUN before enabling application proxy");
            }
        }
        let reset_attempted = matches!(switch, TraySwitch::Proxy);
        commit_state_change_with_writer(
            &PERSIST,
            &STATE,
            |state| {
                let mut next_stored = state.stored.clone();
                match switch {
                    TraySwitch::Proxy => {
                        next_stored.settings.enabled = !next_stored.settings.enabled;
                    }
                    TraySwitch::GlobalOverlay => {
                        next_stored.settings.overlay.global = !next_stored.settings.overlay.global;
                    }
                    TraySwitch::WindowOverlay => {
                        next_stored.settings.overlay.windows = !next_stored.settings.overlay.windows;
                    }
                }
                Ok(next_stored)
            },
            |stored| async move { write_stored_file(&stored).await },
        )
        .await?;
        {
            let mut guard = STATE.lock().await;
            if let Some(state) = guard.as_mut() {
                if reset_attempted {
                    state.attempted = false;
                }
                osd::publish(&state.stored.settings, &state.snapshot);
            }
            drop(guard);
        }
    }
    start_monitor();
    Ok(())
}

pub async fn reset_totals() -> Result<Value> {
    let cancel = active_cancel_token();
    {
        // Hold `HELPER` across sample -> state reset so no concurrent tick can apply an older
        // or interleaved sample across the reset boundary. Lock order: HELPER -> PERSIST -> STATE.
        let mut slot = HELPER.lock().await;
        let boundary = if let Some(helper) = slot.helper.as_mut()
            && helper.is_pipe_healthy()
            && let Ok(counts) = helper.sample(&cancel).await
        {
            let (epoch, seq) = slot.next_sample_seq();
            Some(SampleBoundary { epoch, seq, counts })
        } else {
            None
        };
        let _persist_guard = PERSIST.lock().await;
        let (base_rev, to_write) = {
            let mut guard = STATE.lock().await;
            let state = load(&mut guard).await?;
            let base_rev = state.revision;
            let mut next_stored = state.stored.clone();
            next_stored.totals.clear();
            drop(guard);
            (base_rev, next_stored)
        };
        write_stored_file(&to_write).await?;
        {
            let mut guard = STATE.lock().await;
            if let Some(state) = guard.as_mut() {
                let concurrent_change = state.revision != base_rev;
                state.reset_totals_at_boundary(boundary);
                if !concurrent_change {
                    state.persisted_revision = state.persisted_revision.max(state.revision);
                }
                state.saved_at = Some(Instant::now());
                osd::publish(&state.stored.settings, &state.snapshot);
            }
            drop(guard);
        }
        drop(_persist_guard);
        drop(slot);
    }
    view().await
}

pub async fn processes() -> Result<Value> {
    Ok(serde_json::to_value(
        tokio::task::spawn_blocking(process::running).await??,
    )?)
}

pub(crate) async fn save_overlay_position(x: i32, y: i32) {
    let _ = commit_state_change_with_writer(
        &PERSIST,
        &STATE,
        |state| {
            let mut next_stored = state.stored.clone();
            next_stored.settings.overlay.global_x = x;
            next_stored.settings.overlay.global_y = y;
            Ok(next_stored)
        },
        |stored| async move { write_stored_file(&stored).await },
    )
    .await;
}

async fn acquire_helper_for_shutdown(
    helper_lock: &Mutex<HelperSlot>,
    deadline: Instant,
    budget: Duration,
) -> Result<tokio::sync::MutexGuard<'_, HelperSlot>, ShutdownOutcome> {
    let lock_budget = deadline.saturating_duration_since(Instant::now());
    timeout(lock_budget, helper_lock.lock())
        .await
        .map_err(|_| ShutdownOutcome::LockTimedOut {
            detail: format!("Helper lifecycle lock remained busy for {} ms", budget.as_millis()),
        })
}

async fn shutdown_with_budget(budget: Duration) -> ShutdownOutcome {
    // Establish the absolute deadline BEFORE waiting for `HELPER` or cancelling in-flight ops.
    let deadline = Instant::now() + budget;
    SHUTDOWN_REQUESTED.store(true, Ordering::Release);
    cancel_active_operations();
    MONITOR.wake();

    let mut slot = match acquire_helper_for_shutdown(&HELPER, deadline, budget).await {
        Ok(slot) => slot,
        Err(outcome) => return outcome,
    };

    let sample = if let Some(helper) = slot.helper.as_mut()
        && helper.is_pipe_healthy()
        && deadline.saturating_duration_since(Instant::now()) > Duration::from_millis(1500)
    {
        let sample_cancel = CancellationToken::new();
        match helper.sample_within(Duration::from_millis(300), &sample_cancel).await {
            Ok(counts) => {
                let (epoch, seq) = slot.next_sample_seq();
                Some((epoch, seq, counts))
            }
            Err(_) => None,
        }
    } else {
        None
    };

    let mut outcome = slot.stop_current_until(deadline).await;
    drop(slot);

    if outcome.is_process_confirmed_exited() && !wait_for_external_helper_exit(deadline).await {
        outcome = ShutdownOutcome::ProcessStillRunning {
            pid: None,
            detail: "An external application proxy helper still holds the session mutex".into(),
        };
    }

    {
        let mut guard = STATE.lock().await;
        if let Some(state) = guard.as_mut() {
            if let Some((epoch, seq, counts)) = sample {
                state.apply_sample(epoch, seq, counts);
            }
            state.mark_stopped();
            if !matches!(outcome, ShutdownOutcome::Stopped) {
                state.snapshot.error = Some(outcome.describe());
            }
            osd::publish(&state.stored.settings, &state.snapshot);
        }
        drop(guard);
    }

    let persist_budget = deadline.saturating_duration_since(Instant::now());
    if !persist_budget.is_zero() {
        let _ = timeout(persist_budget, persist_totals_if_needed(true)).await;
    }
    outcome
}

pub(crate) async fn shutdown() -> ShutdownOutcome {
    shutdown_with_budget(NORMAL_SHUTDOWN_BUDGET).await
}

pub(crate) async fn shutdown_for_session_ending() -> ShutdownOutcome {
    shutdown_with_budget(SESSION_ENDING_SHUTDOWN_BUDGET).await
}

pub(crate) fn resume_after_cancelled_exit() {
    SHUTDOWN_REQUESTED.store(false, Ordering::Release);
    reset_active_operations();
    start_monitor();
}

fn spawn_monitor_task(generation: u64) {
    tauri::async_runtime::spawn(async move {
        struct MonitorRunGuard {
            generation: u64,
        }
        impl Drop for MonitorRunGuard {
            fn drop(&mut self) {
                let panicked = std::thread::panicking();
                if let Some(next_gen) = MONITOR.finish_task(self.generation, panicked, is_shutdown_or_exiting) {
                    spawn_monitor_task(next_gen);
                }
            }
        }

        let _guard = MonitorRunGuard { generation };
        loop {
            if MONITOR.should_exit_loop(generation, is_shutdown_or_exiting) {
                break;
            }
            let interval = {
                let mut slot = HELPER.lock().await;
                let interval = run_tick(&mut slot).await;
                drop(slot);
                interval
            };
            if MONITOR.should_exit_loop(generation, is_shutdown_or_exiting) {
                break;
            }
            tokio::select! {
                () = sleep(Duration::from_millis(interval)) => {}
                () = MONITOR.wake.notified() => {}
            }
        }
    });
}

pub fn start_monitor() {
    if let Some(generation) = MONITOR.request_start(is_shutdown_or_exiting) {
        spawn_monitor_task(generation);
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "tests assert by panicking")]
mod tests {
    use super::*;
    use model::{Protocol, Rule};
    use std::os::windows::io::IntoRawHandle as _;
    use std::process::Command;
    use std::sync::Arc;
    use tokio::sync::Barrier;
    use windows_sys::Win32::Foundation::HANDLE;

    fn sample_rule(id: u32, name: &str) -> Rule {
        Rule {
            id,
            name: name.into(),
            pattern: format!("{name}.exe"),
            target_hosts: "*".into(),
            target_ports: "*".into(),
            target_domains: "*".into(),
            protocol: Protocol::Both,
            icon: None,
            action: Action::Proxy,
            enabled: true,
            overlay: true,
        }
    }

    #[test]
    fn validate_deduplicates_normalized_executable_patterns_silently() {
        let mut settings = Settings {
            rules: vec![
                Rule {
                    id: 1,
                    name: "App".into(),
                    pattern: r"C:\Tools\App.exe".into(),
                    target_hosts: "*".into(),
                    target_ports: "*".into(),
                    target_domains: "*".into(),
                    protocol: Protocol::Both,
                    icon: None,
                    action: Action::Proxy,
                    enabled: true,
                    overlay: true,
                },
                Rule {
                    id: 0,
                    name: "App duplicate".into(),
                    pattern: "  c:/tools/app.exe  ".into(),
                    target_hosts: " ".into(),
                    target_ports: String::new(),
                    target_domains: "*".into(),
                    protocol: Protocol::Both,
                    icon: None,
                    action: Action::Proxy,
                    enabled: true,
                    overlay: true,
                },
                Rule {
                    id: 0,
                    name: "App custom port".into(),
                    pattern: r"C:\Tools\App.exe".into(),
                    target_hosts: "*".into(),
                    target_ports: "443".into(),
                    target_domains: "*".into(),
                    protocol: Protocol::Tcp,
                    icon: None,
                    action: Action::Direct,
                    enabled: true,
                    overlay: true,
                },
            ],
            ..Settings::default()
        };
        let mut last_id = 1;
        validate(&mut settings, &mut last_id).expect("validate should succeed");
        assert_eq!(settings.rules.len(), 2);
        assert_eq!(settings.rules[0].id, 1);
        assert_eq!(settings.rules[0].pattern, r"C:\Tools\App.exe");
        assert_eq!(settings.rules[1].id, 2);
        assert_eq!(settings.rules[1].target_ports, "443");
        assert_eq!(settings.rules[1].protocol, Protocol::Tcp);
        assert_eq!(last_id, 2);
    }

    #[tokio::test]
    async fn background_persist_cannot_overwrite_newer_user_settings_or_clear_dirty() -> Result<()> {
        let persist_lock = Arc::new(Mutex::new(()));
        let initial = Controller {
            stored: Stored {
                last_id: 1,
                settings: Settings {
                    enabled: true,
                    rules: vec![sample_rule(1, "OldApp")],
                    ..Settings::default()
                },
                totals: BTreeMap::new(),
            },
            revision: 1,
            persisted_revision: 0,
            ..Controller::default()
        };
        let state_lock = Arc::new(Mutex::new(Some(initial)));
        let disk = Arc::new(parking_lot::Mutex::new(Stored::default()));
        let bg_writing = Arc::new(Barrier::new(2));
        let release_bg = Arc::new(Barrier::new(2));

        let bg_task = {
            let persist_lock = Arc::clone(&persist_lock);
            let state_lock = Arc::clone(&state_lock);
            let disk = Arc::clone(&disk);
            let bg_writing = Arc::clone(&bg_writing);
            let release_bg = Arc::clone(&release_bg);
            tokio::spawn(async move {
                persist_latest_with_writer(&persist_lock, &state_lock, false, move |stored| {
                    let disk = Arc::clone(&disk);
                    let bg_writing = Arc::clone(&bg_writing);
                    let release_bg = Arc::clone(&release_bg);
                    async move {
                        // Signal that background flush holds PERSIST with rev=1 snapshot.
                        bg_writing.wait().await;
                        // Hold until user has mutated STATE to rev=2 and queued behind PERSIST.
                        release_bg.wait().await;
                        *disk.lock() = stored;
                        Ok(())
                    }
                })
                .await
            })
        };

        // Wait until background flush has taken snapshot rev=1.
        bg_writing.wait().await;

        // User concurrently saves a newer rule (rev=2) while background write is in flight.
        {
            let mut guard = state_lock.lock().await;
            let state = guard.as_mut().expect("state loaded");
            state.stored.settings.rules.push(sample_rule(2, "NewApp"));
            state.stored.last_id = 2;
            state.bump_revision();
            let rev = state.revision;
            drop(guard);
            assert_eq!(rev, 2);
        }

        // Start user's forced persist (blocks on PERSIST behind background flush).
        let user_task = {
            let persist_lock = Arc::clone(&persist_lock);
            let state_lock = Arc::clone(&state_lock);
            let disk = Arc::clone(&disk);
            tokio::spawn(async move {
                persist_latest_with_writer(&persist_lock, &state_lock, true, move |stored| {
                    let disk = Arc::clone(&disk);
                    async move {
                        *disk.lock() = stored;
                        Ok(())
                    }
                })
                .await
            })
        };

        // Release background write; it writes rev=1, must NOT clear rev=2's dirty flag,
        // and user_task then writes rev=2 so disk ends with rev=2.
        release_bg.wait().await;
        bg_task.await??;
        user_task.await??;

        let on_disk = disk.lock().clone();
        assert_eq!(on_disk.settings.rules.len(), 2);
        assert_eq!(on_disk.settings.rules[1].name, "NewApp");

        let (rev, persisted_rev, dirty) = {
            let guard = state_lock.lock().await;
            let state = guard.as_ref().expect("state loaded");
            let summary = (state.revision, state.persisted_revision, state.is_dirty());
            drop(guard);
            summary
        };
        assert_eq!(rev, 2);
        assert_eq!(persisted_rev, 2);
        assert!(!dirty);
        Ok(())
    }

    #[test]
    fn monitor_lifecycle_covers_all_exit_cancellation_and_panic_races() {
        let lifecycle = MonitorLifecycle::new();
        let exiting = AtomicBool::new(false);
        let is_exiting = || exiting.load(Ordering::Acquire);

        // 1. Normal start + duplicate start idempotency.
        let gen1 = lifecycle.request_start(is_exiting).expect("initial start");
        assert!(lifecycle.request_start(is_exiting).is_none());

        // 2. Exit cancelled BEFORE task runs `should_exit_loop`: task must NOT exit.
        exiting.store(true, Ordering::Release);
        assert!(lifecycle.request_start(is_exiting).is_none());
        exiting.store(false, Ordering::Release);
        assert!(lifecycle.request_start(is_exiting).is_none());
        assert!(!lifecycle.should_exit_loop(gen1, is_exiting));

        // 3. Exit cancelled AFTER `should_exit_loop` returned true, BEFORE `finish_task` runs.
        exiting.store(true, Ordering::Release);
        assert!(lifecycle.should_exit_loop(gen1, is_exiting));
        exiting.store(false, Ordering::Release);
        // Recovery arrives before gen1 drops -> sets restart_requested=true.
        assert!(lifecycle.request_start(is_exiting).is_none());
        // gen1 drops -> immediately returns Some(gen2) so no recovery is lost!
        let gen2 = lifecycle
            .finish_task(gen1, false, is_exiting)
            .expect("must respawn after aborted exit");
        assert_ne!(gen1, gen2);

        // 4. Exit completes normally, then exit is cancelled AFTER `finish_task` already ran.
        exiting.store(true, Ordering::Release);
        assert!(lifecycle.should_exit_loop(gen2, is_exiting));
        assert!(lifecycle.finish_task(gen2, false, is_exiting).is_none());
        exiting.store(false, Ordering::Release);
        let gen3 = lifecycle
            .request_start(is_exiting)
            .expect("must start fresh after normal teardown");
        assert_ne!(gen2, gen3);

        // 5. Panic teardown must NOT trigger infinite auto-respawn even if restart_requested.
        assert!(lifecycle.request_start(is_exiting).is_none());
        assert!(lifecycle.finish_task(gen3, true, is_exiting).is_none());
        // Subsequent explicit recovery start still works cleanly.
        assert!(lifecycle.request_start(is_exiting).is_some());
    }

    #[test]
    fn monitor_lifecycle_concurrent_finish_and_recovery_never_loses_or_duplicates_monitor() {
        for _ in 0..200 {
            let lifecycle = Arc::new(MonitorLifecycle::new());
            let exiting = Arc::new(AtomicBool::new(false));
            let gen1 = lifecycle
                .request_start(|| exiting.load(Ordering::Acquire))
                .expect("start");
            exiting.store(true, Ordering::Release);
            assert!(lifecycle.should_exit_loop(gen1, || exiting.load(Ordering::Acquire)));
            exiting.store(false, Ordering::Release);

            let barrier = Arc::new(std::sync::Barrier::new(2));
            let t1 = {
                let lifecycle = Arc::clone(&lifecycle);
                let exiting = Arc::clone(&exiting);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    lifecycle.finish_task(gen1, false, || exiting.load(Ordering::Acquire))
                })
            };
            let t2 = {
                let lifecycle = Arc::clone(&lifecycle);
                let exiting = Arc::clone(&exiting);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    lifecycle.request_start(|| exiting.load(Ordering::Acquire))
                })
            };

            let spawned_by_finish = t1.join().expect("join finish");
            let spawned_by_request = t2.join().expect("join request");
            let spawned_count = usize::from(spawned_by_finish.is_some()) + usize::from(spawned_by_request.is_some());
            assert_eq!(spawned_count, 1, "exactly one monitor must be spawned");
        }
    }

    #[test]
    fn stats_sampling_rejects_stale_samples_respects_reset_boundary_helper_restart_and_rule_deletion() {
        let mut ctrl = Controller {
            stored: Stored {
                last_id: 2,
                settings: Settings {
                    enabled: true,
                    rules: vec![sample_rule(1, "App1"), sample_rule(2, "App2")],
                    ..Settings::default()
                },
                totals: BTreeMap::new(),
            },
            ..Controller::default()
        };

        // Epoch 1, seq 1: initial traffic.
        assert!(ctrl.apply_sample(
            1,
            1,
            vec![
                (
                    1,
                    Counters {
                        sent: 100,
                        received: 200,
                        ..Counters::default()
                    },
                ),
                (
                    2,
                    Counters {
                        sent: 50,
                        received: 75,
                        ..Counters::default()
                    },
                ),
            ],
        ));
        assert_eq!(ctrl.stored.totals[&1].sent, 100);
        assert_eq!(ctrl.snapshot.rules[&1].upload_total, 100);

        // Reset at epoch 1, seq 2 with cumulative counters (150, 300): pre-reset bytes absorbed.
        ctrl.reset_totals_at_boundary(Some(SampleBoundary {
            epoch: 1,
            seq: 2,
            counts: vec![(
                1,
                Counters {
                    sent: 150,
                    received: 300,
                    ..Counters::default()
                },
            )],
        }));
        assert!(ctrl.stored.totals.is_empty());
        assert_eq!(ctrl.snapshot.rules[&1].upload_total, 0);
        assert_eq!(ctrl.snapshot.rules[&1].session_upload, 0);

        // Stale sample (epoch 1, seq 1) arriving late must be ignored without rewinding baseline.
        assert!(!ctrl.apply_sample(
            1,
            1,
            vec![(
                1,
                Counters {
                    sent: 100,
                    received: 200,
                    ..Counters::default()
                },
            )],
        ));

        // Next sample (epoch 1, seq 3) with 180 sent -> only +30 post-reset bytes counted!
        assert!(ctrl.apply_sample(
            1,
            3,
            vec![(
                1,
                Counters {
                    sent: 180,
                    received: 340,
                    ..Counters::default()
                },
            )],
        ));
        assert_eq!(ctrl.stored.totals[&1].sent, 30);
        assert_eq!(ctrl.stored.totals[&1].received, 40);

        // Delete rule 2; a sample containing rule 2 must NOT recreate totals or stats for rule 2.
        ctrl.stored.settings.rules.retain(|r| r.id != 2);
        ctrl.stored.totals.remove(&2);
        ctrl.snapshot.rules.remove(&2);
        assert!(ctrl.apply_sample(
            1,
            4,
            vec![(
                2,
                Counters {
                    sent: 999,
                    received: 999,
                    ..Counters::default()
                },
            )],
        ));
        assert!(!ctrl.stored.totals.contains_key(&2));
        assert!(!ctrl.snapshot.rules.contains_key(&2));

        // Helper restarts (epoch 2, seq 1) with DLL counters reset to 25/35 -> accumulated cleanly.
        assert!(ctrl.apply_sample(
            2,
            1,
            vec![(
                1,
                Counters {
                    sent: 25,
                    received: 35,
                    ..Counters::default()
                },
            )],
        ));
        assert_eq!(ctrl.stored.totals[&1].sent, 55);
        assert_eq!(ctrl.stored.totals[&1].received, 75);
    }

    #[tokio::test]
    async fn helper_slot_blocks_restart_until_previous_process_exits_and_reports_still_running() -> Result<()> {
        let child = Command::new("ping.exe")
            .args(["-n", "30", "127.0.0.1"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn child process");
        let pid = child.id();
        let raw = child.into_raw_handle() as HANDLE;
        let process = ChildProcess::from_raw_handle_for_test(pid, raw)?;

        let mut slot = HelperSlot::new();
        slot.pending_exit = Some(process.clone());

        let blocked = slot.reclaim_pending_exit(Duration::from_millis(50)).await;
        assert!(blocked.is_err(), "must not clear pending_exit while process is alive");
        assert!(slot.pending_exit.is_some());

        let stop_outcome = slot
            .stop_current_until(Instant::now() + Duration::from_millis(50))
            .await;
        assert!(!stop_outcome.is_process_confirmed_exited());
        assert!(matches!(
            stop_outcome,
            ShutdownOutcome::ProcessStillRunning { pid: Some(p), .. } if p == pid
        ));

        process.terminate_fallback()?;
        let stop_outcome = slot.stop_current_until(Instant::now() + Duration::from_secs(2)).await;
        assert!(stop_outcome.is_process_confirmed_exited());
        assert!(slot.pending_exit.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn helper_slot_repeated_stop_is_idempotent() {
        let mut slot = HelperSlot::new();
        assert!(
            slot.stop_current_until(Instant::now() + Duration::from_millis(100))
                .await
                .is_process_confirmed_exited()
        );
        assert!(
            slot.stop_current_until(Instant::now() + Duration::from_millis(100))
                .await
                .is_process_confirmed_exited()
        );
    }

    #[tokio::test]
    async fn shutdown_deadline_covers_helper_lock_contention_and_times_out_promptly() {
        let helper_lock = Arc::new(Mutex::new(HelperSlot::new()));
        let held_guard = helper_lock.lock().await;

        let budget = Duration::from_millis(80);
        let started = Instant::now();
        let outcome = acquire_helper_for_shutdown(&helper_lock, started + budget, budget)
            .await
            .err()
            .expect("held lock must time out within shutdown budget");
        let elapsed = started.elapsed();

        assert!(matches!(outcome, ShutdownOutcome::LockTimedOut { .. }));
        assert!(!outcome.is_process_confirmed_exited());
        assert!(
            elapsed < Duration::from_millis(500),
            "lock timeout exceeded expected budget bound: {elapsed:?}"
        );
        drop(held_guard);
    }

    #[tokio::test]
    async fn failed_disk_write_leaves_in_memory_state_and_revision_untouched() -> Result<()> {
        let persist_lock = Mutex::new(());
        let initial = Controller {
            stored: Stored {
                last_id: 1,
                settings: Settings {
                    enabled: true,
                    rules: vec![sample_rule(1, "KeepMe")],
                    ..Settings::default()
                },
                totals: BTreeMap::from([(1, model::Totals { sent: 42, received: 84 })]),
            },
            revision: 3,
            persisted_revision: 3,
            ..Controller::default()
        };
        let state_lock = Mutex::new(Some(initial));

        let err = commit_state_change_with_writer(
            &persist_lock,
            &state_lock,
            |state| {
                let mut next = state.stored.clone();
                next.settings.rules.clear();
                Ok(next)
            },
            |_| async { Err(anyhow::anyhow!("simulated disk full")) },
        )
        .await
        .expect_err("disk error must propagate");
        assert!(err.to_string().contains("simulated disk full"));

        let (rule_names, total_sent, rev, persisted_rev, dirty) = {
            let guard = state_lock.lock().await;
            let state = guard.as_ref().expect("state loaded");
            let names: Vec<String> = state.stored.settings.rules.iter().map(|r| r.name.clone()).collect();
            let summary = (
                names,
                state.stored.totals[&1].sent,
                state.revision,
                state.persisted_revision,
                state.is_dirty(),
            );
            drop(guard);
            summary
        };
        assert_eq!(rule_names, vec!["KeepMe".to_owned()]);
        assert_eq!(total_sent, 42);
        assert_eq!(rev, 3);
        assert_eq!(persisted_rev, 3);
        assert!(!dirty);
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_sample_and_reset_totals_preserves_exact_boundary() -> Result<()> {
        let helper_lock = Arc::new(Mutex::new(HelperSlot {
            helper_epoch: 1,
            sample_seq: 0,
            ..HelperSlot::new()
        }));
        let state_lock = Arc::new(Mutex::new(Some(Controller {
            stored: Stored {
                last_id: 1,
                settings: Settings {
                    enabled: true,
                    rules: vec![sample_rule(1, "App1")],
                    ..Settings::default()
                },
                totals: BTreeMap::new(),
            },
            ..Controller::default()
        })));
        let sample_taken = Arc::new(Barrier::new(2));
        let reset_queued = Arc::new(Barrier::new(2));

        // Task 1: simulates a monitor tick holding HELPER while taking seq=1 (100/200),
        // then releasing HELPER before applying to STATE — while Task 2 runs reset_totals.
        let tick_task = {
            let helper_lock = Arc::clone(&helper_lock);
            let state_lock = Arc::clone(&state_lock);
            let sample_taken = Arc::clone(&sample_taken);
            let reset_queued = Arc::clone(&reset_queued);
            tokio::spawn(async move {
                let (epoch, seq) = {
                    let mut slot = helper_lock.lock().await;
                    let pair = slot.next_sample_seq();
                    drop(slot);
                    pair
                };
                sample_taken.wait().await;
                // Wait until reset_totals has already applied seq=2 (150/250) to STATE.
                reset_queued.wait().await;
                let applied = {
                    let mut guard = state_lock.lock().await;
                    let state = guard.as_mut().expect("state");
                    let applied = state.apply_sample(
                        epoch,
                        seq,
                        vec![(
                            1,
                            Counters {
                                sent: 100,
                                received: 200,
                                ..Counters::default()
                            },
                        )],
                    );
                    drop(guard);
                    applied
                };
                assert!(!applied, "stale pre-reset sample must be rejected after reset");
            })
        };

        sample_taken.wait().await;
        // Task 2: reset_totals holds HELPER, acquires seq=2 (150/250), resets STATE at boundary.
        {
            let mut slot = helper_lock.lock().await;
            let (epoch, seq) = slot.next_sample_seq();
            let mut guard = state_lock.lock().await;
            let state = guard.as_mut().expect("state");
            state.reset_totals_at_boundary(Some(SampleBoundary {
                epoch,
                seq,
                counts: vec![(
                    1,
                    Counters {
                        sent: 150,
                        received: 250,
                        ..Counters::default()
                    },
                )],
            }));
            drop(guard);
            drop(slot);
        }
        reset_queued.wait().await;
        tick_task.await?;

        // Post-reset sample seq=3 (190/280) must count ONLY +40/+30, never re-adding pre-reset bytes.
        let mut slot = helper_lock.lock().await;
        let (epoch, seq) = slot.next_sample_seq();
        drop(slot);
        let (applied, totals_sent, totals_received, session_up, session_down) = {
            let mut guard = state_lock.lock().await;
            let state = guard.as_mut().expect("state");
            let applied = state.apply_sample(
                epoch,
                seq,
                vec![(
                    1,
                    Counters {
                        sent: 190,
                        received: 280,
                        ..Counters::default()
                    },
                )],
            );
            let summary = (
                applied,
                state.stored.totals[&1].sent,
                state.stored.totals[&1].received,
                state.snapshot.rules[&1].session_upload,
                state.snapshot.rules[&1].session_download,
            );
            drop(guard);
            summary
        };
        assert!(applied);
        assert_eq!(totals_sent, 40);
        assert_eq!(totals_received, 30);
        assert_eq!(session_up, 40);
        assert_eq!(session_down, 30);
        Ok(())
    }
}
