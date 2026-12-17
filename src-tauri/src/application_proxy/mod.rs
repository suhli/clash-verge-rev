mod engine;
mod model;
mod osd;
mod process;
mod transport;

use crate::{
    config::Config,
    core::handle::Handle,
    utils::{dirs, help},
};
use anyhow::{Context as _, Result, ensure};
use clash_verge_logging::{Type, logging};
use engine::{Counters, Endpoint, Plan};
use model::{Action, RuleStats, Settings, Snapshot, Stored, View};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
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
use transport::{ChildProcess, Helper};

pub use transport::run_helper;

const NORMAL_SHUTDOWN_BUDGET: Duration = Duration::from_secs(9);
const SESSION_ENDING_SHUTDOWN_BUDGET: Duration = Duration::from_millis(1500);
const PENDING_EXIT_TICK_WAIT: Duration = Duration::from_millis(200);
const PENDING_EXIT_SHUTDOWN_WAIT: Duration = Duration::from_secs(2);

// Lock ordering: always acquire `HELPER` before `STATE` when both are needed, and never hold
// `STATE` across blocking/IPC helper operations so UI queries and tray reads stay non-blocking.
static HELPER: Mutex<HelperSlot> = Mutex::const_new(HelperSlot::new());
static STATE: Mutex<Option<Controller>> = Mutex::const_new(None);
static MONITOR: MonitorLifecycle = MonitorLifecycle::new();

struct MonitorLifecycle {
    running: AtomicBool,
    wanted: AtomicBool,
    wake: Notify,
}

impl MonitorLifecycle {
    const fn new() -> Self {
        Self {
            running: AtomicBool::new(false),
            wanted: AtomicBool::new(false),
            wake: Notify::const_new(),
        }
    }

    fn request_start(&self, is_exiting: bool) -> bool {
        if is_exiting {
            return false;
        }
        self.wanted.store(true, Ordering::Release);
        if self
            .running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            true
        } else {
            self.wake.notify_one();
            false
        }
    }

    fn mark_stopping_for_exit(&self) {
        self.wanted.store(false, Ordering::Release);
    }

    /// Releases the running slot and returns `true` when a concurrent `request_start` raced
    /// with loop teardown after exit was aborted, requiring an immediate respawn.
    fn finish_run(&self, is_exiting: bool) -> bool {
        self.running.store(false, Ordering::Release);
        if !is_exiting && self.wanted.load(Ordering::Acquire) {
            self.running
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        } else {
            false
        }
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
}

impl HelperSlot {
    const fn new() -> Self {
        Self {
            helper: None,
            applied: None,
            probe: None,
            pending_exit: None,
        }
    }

    async fn reclaim_pending_exit(&mut self, wait: Duration) -> Result<()> {
        let Some(process) = self.pending_exit.take() else {
            return Ok(());
        };
        match process.wait_exit(wait).await {
            Ok(true) => Ok(()),
            Ok(false) => {
                let pid = process.pid();
                self.pending_exit = Some(process);
                anyhow::bail!("Previous application proxy helper (PID {pid}) has not exited yet")
            }
            Err(error) => {
                self.pending_exit = Some(process);
                Err(error)
            }
        }
    }

    async fn stop_current(&mut self, budget: Duration) -> Option<anyhow::Error> {
        let mut stop_error = None;
        if let Some(helper) = self.helper.take() {
            let outcome = helper.stop(budget).await;
            if let Some(error) = outcome.error {
                logging!(warn, Type::System, "Application proxy helper stop error: {error:#}");
                stop_error = Some(error);
            }
            if let Some(process) = outcome.unexited_process {
                self.pending_exit = Some(process);
            }
        } else if self.pending_exit.is_some() {
            let wait = budget.min(PENDING_EXIT_SHUTDOWN_WAIT);
            if let Err(error) = self.reclaim_pending_exit(wait).await {
                stop_error = Some(error);
            }
        }
        self.applied = None;
        self.probe = None;
        stop_error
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
    dirty: bool,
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

async fn save(stored: &Stored) -> Result<()> {
    let path = settings_path()?;
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    help::save_yaml_str(&path, &serde_json::to_string_pretty(stored)?, None).await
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

pub(crate) async fn tun_conflict() -> bool {
    STATE
        .lock()
        .await
        .as_ref()
        .is_some_and(|state| state.stored.settings.enabled)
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

impl Controller {
    fn view(&self) -> View {
        View {
            settings: self.stored.settings.clone(),
            stats: self.snapshot.clone(),
        }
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

    fn apply_sample(&mut self, counts: Vec<(u32, Counters)>) {
        let instant = Instant::now();
        let elapsed = self
            .sampled_at
            .replace(instant)
            .map(|before| instant.duration_since(before));
        for (id, count) in counts {
            let prev = self.previous.insert(id, count).unwrap_or_default();
            let sent = count.sent.saturating_sub(prev.sent);
            let received = count.received.saturating_sub(prev.received);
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
            stat.failures = stat.failures.saturating_add(count.failed.saturating_sub(prev.failed));
            let established = count.established.saturating_sub(prev.established);
            if let Some(mean) = count
                .connect_ms
                .saturating_sub(prev.connect_ms)
                .checked_div(established)
            {
                stat.connection_delay = Some(stat.connection_delay.map_or(mean, |old| (old * 3 + mean) / 4));
            }
            self.dirty |= sent != 0 || received != 0;
        }
    }

    fn needs_persist(&self, force: bool) -> bool {
        self.dirty
            && (force
                || self
                    .saved_at
                    .is_none_or(|instant| instant.elapsed() >= Duration::from_secs(15)))
    }
}

async fn persist_totals_if_needed(force: bool) -> Result<()> {
    let to_save = {
        let mut guard = STATE.lock().await;
        let state = load(&mut guard).await?;
        let snapshot = state.needs_persist(force).then(|| state.stored.clone());
        drop(guard);
        snapshot
    };
    if let Some(stored) = to_save {
        save(&stored).await?;
        let mut guard = STATE.lock().await;
        if let Some(state) = guard.as_mut() {
            state.saved_at = Some(Instant::now());
            state.dirty = false;
        }
        drop(guard);
    }
    Ok(())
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
    if let Some(helper) = slot.helper.as_mut()
        && let Ok(counts) = helper.sample().await
    {
        let mut guard = STATE.lock().await;
        if let Some(state) = guard.as_mut() {
            state.apply_sample(counts);
        }
        drop(guard);
    }
    let stop_error = slot.stop_current(NORMAL_SHUTDOWN_BUDGET).await;
    let mut guard = STATE.lock().await;
    if let Some(state) = guard.as_mut() {
        state.mark_stopped();
        state.attempted = false;
        state.snapshot.error = stop_error.map(|error| format!("{error:#}"));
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

async fn tick_active_helper(slot: &mut HelperSlot, settings: &Settings, attempted: bool) -> Result<(bool, bool)> {
    if slot.helper.as_ref().is_some_and(Helper::has_exited) {
        let _ = slot.stop_current(Duration::from_millis(500)).await;
        anyhow::bail!("Application proxy helper exited unexpectedly");
    }

    if slot.helper.is_none() && !attempted {
        slot.reclaim_pending_exit(PENDING_EXIT_TICK_WAIT).await?;
        ensure!(
            !Handle::global().is_exiting(),
            "Application is exiting; refusing to start application proxy helper"
        );
        {
            let mut guard = STATE.lock().await;
            if let Some(state) = guard.as_mut() {
                state.attempted = true;
            }
            drop(guard);
        }
        match Helper::start().await {
            Ok(helper) => slot.helper = Some(helper),
            Err((error, unexited)) => {
                if let Some(process) = unexited {
                    slot.pending_exit = Some(process);
                }
                return Err(error);
            }
        }
    }

    let Some(helper) = slot.helper.as_mut() else {
        return Ok((false, false));
    };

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
    let plan = Plan {
        endpoint,
        bypass_ports,
        rules: settings.rules.iter().map(engine::EngineRule::from).collect(),
        fail_open: settings.fail_open,
        ready,
    };
    if slot.applied.as_ref() != Some(&plan) {
        helper.apply(plan.clone()).await?;
        slot.applied = Some(plan);
    }
    let counts = helper.sample().await?;
    {
        let mut guard = STATE.lock().await;
        if let Some(state) = guard.as_mut() {
            state.apply_sample(counts);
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

    let has_rules = settings
        .rules
        .iter()
        .any(|rule| rule.enabled && rule.action != Action::Direct);
    if !settings.enabled || !has_rules || tun_conflict || Handle::global().is_exiting() {
        stop_when_inactive(slot).await;
        return 1000;
    }

    match tick_active_helper(slot, &settings, attempted).await {
        Ok((true, check_global_node)) => refresh_global_node_if_due(check_global_node).await,
        Ok((false, _)) => {}
        Err(error) => {
            let _ = slot.stop_current(NORMAL_SHUTDOWN_BUDGET).await;
            let mut guard = STATE.lock().await;
            if let Some(state) = guard.as_mut() {
                state.mark_stopped();
                state.snapshot.error = Some(format!("{error:#}"));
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

pub async fn save_settings(settings: Value) -> Result<Value> {
    let mut settings: Settings = serde_json::from_value(settings)?;
    {
        let _configuration = Config::lock_config_write().await;
        ensure!(
            !settings.enabled || !tun_active().await,
            "Turn off TUN before enabling application proxy"
        );
        let mut guard = STATE.lock().await;
        let state = load(&mut guard).await?;
        let mut stored = state.stored.clone();
        validate(&mut settings, &mut stored.last_id)?;
        stored.settings = settings;
        stored
            .totals
            .retain(|id, _| stored.settings.rules.iter().any(|rule| rule.id == *id));
        save(&stored).await?;
        state
            .snapshot
            .rules
            .retain(|id, _| stored.settings.rules.iter().any(|rule| rule.id == *id));
        state.attempted = false;
        state.stored = stored;
        osd::publish(&state.stored.settings, &state.snapshot);
        drop(guard);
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
        let mut guard = STATE.lock().await;
        let state = load(&mut guard).await?;
        let mut stored = state.stored.clone();
        match switch {
            TraySwitch::Proxy => {
                let enabled = !stored.settings.enabled;
                ensure!(
                    !enabled || !tun_active().await,
                    "Turn off TUN before enabling application proxy"
                );
                stored.settings.enabled = enabled;
                state.attempted = false;
            }
            TraySwitch::GlobalOverlay => stored.settings.overlay.global = !stored.settings.overlay.global,
            TraySwitch::WindowOverlay => stored.settings.overlay.windows = !stored.settings.overlay.windows,
        }
        save(&stored).await?;
        state.stored = stored;
        osd::publish(&state.stored.settings, &state.snapshot);
        drop(guard);
    }
    start_monitor();
    Ok(())
}

pub async fn reset_totals() -> Result<Value> {
    let sample = {
        let mut slot = HELPER.lock().await;
        let counts = if let Some(helper) = slot.helper.as_mut() {
            helper.sample().await.ok()
        } else {
            None
        };
        drop(slot);
        counts
    };
    {
        let mut guard = STATE.lock().await;
        let state = load(&mut guard).await?;
        if let Some(counts) = sample {
            state.apply_sample(counts);
        }
        let mut stored = state.stored.clone();
        stored.totals.clear();
        save(&stored).await?;
        state.stored = stored;
        for stat in state.snapshot.rules.values_mut() {
            stat.upload_total = 0;
            stat.download_total = 0;
            stat.session_upload = 0;
            stat.session_download = 0;
        }
        drop(guard);
    }
    view().await
}

pub async fn processes() -> Result<Value> {
    Ok(serde_json::to_value(
        tokio::task::spawn_blocking(process::running).await??,
    )?)
}

pub(crate) async fn save_overlay_position(x: i32, y: i32) {
    let mut guard = STATE.lock().await;
    if let Ok(state) = load(&mut guard).await {
        let mut stored = state.stored.clone();
        stored.settings.overlay.global_x = x;
        stored.settings.overlay.global_y = y;
        if save(&stored).await.is_ok() {
            state.stored = stored;
        }
    }
}

async fn shutdown_with_budget(budget: Duration) {
    MONITOR.wake();
    let sample = {
        let mut slot = HELPER.lock().await;
        let counts = if let Some(helper) = slot.helper.as_mut() {
            timeout(Duration::from_millis(500), helper.sample())
                .await
                .ok()
                .and_then(Result::ok)
        } else {
            None
        };
        let _ = slot.stop_current(budget).await;
        drop(slot);
        counts
    };
    {
        let mut guard = STATE.lock().await;
        if let Some(state) = guard.as_mut() {
            if let Some(counts) = sample {
                state.apply_sample(counts);
            }
            state.mark_stopped();
            osd::publish(&state.stored.settings, &state.snapshot);
        }
        drop(guard);
    }
    let _ = persist_totals_if_needed(true).await;
}

pub(crate) async fn shutdown() {
    shutdown_with_budget(NORMAL_SHUTDOWN_BUDGET).await;
}

pub(crate) async fn shutdown_for_session_ending() {
    shutdown_with_budget(SESSION_ENDING_SHUTDOWN_BUDGET).await;
}

fn spawn_monitor_task() {
    tauri::async_runtime::spawn(async {
        struct MonitorRunGuard;
        impl Drop for MonitorRunGuard {
            fn drop(&mut self) {
                if MONITOR.finish_run(Handle::global().is_exiting()) {
                    spawn_monitor_task();
                }
            }
        }

        let _guard = MonitorRunGuard;
        loop {
            if Handle::global().is_exiting() {
                MONITOR.mark_stopping_for_exit();
                break;
            }
            let interval = {
                let mut slot = HELPER.lock().await;
                let interval = run_tick(&mut slot).await;
                drop(slot);
                interval
            };
            if Handle::global().is_exiting() {
                MONITOR.mark_stopping_for_exit();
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
    if MONITOR.request_start(Handle::global().is_exiting()) {
        spawn_monitor_task();
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "tests assert by panicking")]
mod tests {
    use super::*;
    use model::{Protocol, Rule};
    use std::os::windows::io::IntoRawHandle as _;
    use std::process::Command;
    use windows_sys::Win32::Foundation::HANDLE;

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

    #[test]
    fn monitor_lifecycle_restarts_after_aborted_exit_and_handles_teardown_race() {
        let lifecycle = MonitorLifecycle::new();

        // Initial start claims the monitor slot; duplicate start only wakes.
        assert!(lifecycle.request_start(false));
        assert!(!lifecycle.request_start(false));

        // While exiting, new starts are ignored.
        assert!(!lifecycle.request_start(true));

        // Monitor sees exiting=true and tears down cleanly.
        lifecycle.mark_stopping_for_exit();
        assert!(!lifecycle.finish_run(true));

        // Exit is aborted (is_exiting becomes false): monitor can restart cleanly.
        assert!(lifecycle.request_start(false));

        // Simulate teardown race: monitor saw exiting=true and cleared `wanted`, then exit
        // aborted and `request_start(false)` arrived BEFORE `finish_run(false)`.
        lifecycle.mark_stopping_for_exit();
        assert!(!lifecycle.request_start(false));
        assert!(lifecycle.finish_run(false));

        // Cleanup to stopped state.
        lifecycle.mark_stopping_for_exit();
        assert!(!lifecycle.finish_run(true));
    }

    #[tokio::test]
    async fn helper_slot_blocks_restart_until_previous_process_exits() -> Result<()> {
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

        process.terminate_fallback()?;
        slot.reclaim_pending_exit(Duration::from_secs(2)).await?;
        assert!(slot.pending_exit.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn helper_slot_repeated_stop_is_idempotent() {
        let mut slot = HelperSlot::new();
        assert!(slot.stop_current(Duration::from_millis(100)).await.is_none());
        assert!(slot.stop_current(Duration::from_millis(100)).await.is_none());
    }
}
