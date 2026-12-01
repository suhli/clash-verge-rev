pub mod apps;
#[cfg(all(target_os = "macos", feature = "proxybridge-macos"))]
mod cli;
pub mod model;
pub mod planner;
#[cfg(all(target_os = "macos", feature = "proxybridge-macos"))]
mod secondary_core;

#[cfg(all(target_os = "macos", feature = "proxybridge-macos"))]
mod runtime {
    use super::{
        apps,
        cli::{CliRunner, detect_install},
        model::{Action, Settings, Snapshot, Stored, View, validate_settings},
        planner::{build_plan, collect_required_routes, extract_main_endpoint, extract_routing_options},
        secondary_core::SecondaryCore,
    };
    use crate::{
        config::Config,
        core::handle::Handle,
        utils::{dirs, help},
    };
    use anyhow::{Context as _, Result, ensure};
    use serde_json::Value;
    use std::{
        collections::BTreeSet,
        path::PathBuf,
        sync::OnceLock,
        time::{Duration, Instant},
    };
    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        net::TcpStream,
        sync::Mutex,
        time::{sleep, timeout},
    };

    static STATE: Mutex<Option<Controller>> = Mutex::const_new(None);
    static STARTED: OnceLock<()> = OnceLock::new();

    #[derive(Default)]
    struct Controller {
        stored: Stored,
        snapshot: Snapshot,
        cli: CliRunner,
        secondary: SecondaryCore,
        probe: Option<(Option<u16>, Instant, bool)>,
        system_proxy_checked_at: Option<Instant>,
        install_checked_at: Option<Instant>,
    }

    fn settings_path() -> Result<PathBuf> {
        Ok(dirs::app_home_dir()?.join("application-proxy-macos.json"))
    }

    async fn load(state: &mut Option<Controller>) -> Result<&mut Controller> {
        if state.is_none() {
            let stored: Stored = match tokio::fs::read(settings_path()?).await {
                Ok(bytes) => serde_json::from_slice(&bytes).context("Reading application proxy configuration")?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Stored::default(),
                Err(error) => return Err(error).context("Reading application proxy configuration"),
            };
            let proxybridge = tokio::task::spawn_blocking(|| detect_install(None))
                .await
                .unwrap_or_default();
            *state = Some(Controller {
                stored,
                snapshot: Snapshot {
                    proxybridge,
                    ..Snapshot::default()
                },
                install_checked_at: Some(Instant::now()),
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
        help::save_yaml_str(&path, &serde_json::to_string_pretty(stored)?).await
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

    async fn socks_ready(port: u16, user: &str, password: &str) -> Result<bool> {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
        let greeting: &[u8] = if user.is_empty() { &[5, 1, 0] } else { &[5, 2, 0, 2] };
        stream.write_all(greeting).await?;
        let mut answer = [0; 2];
        stream.read_exact(&mut answer).await?;
        if answer == [5, 0] {
            return Ok(true);
        }
        if answer != [5, 2] || user.is_empty() {
            return Ok(false);
        }
        let mut login = vec![1, user.len() as u8];
        login.extend(user.as_bytes());
        login.push(password.len() as u8);
        login.extend(password.as_bytes());
        stream.write_all(&login).await?;
        stream.read_exact(&mut answer).await?;
        Ok(answer == [1, 0])
    }

    impl Controller {
        async fn stop_all(&mut self) {
            self.cli.stop().await;
            self.secondary.stop();
            self.secondary.clear_ports();
            self.snapshot.running = false;
            self.snapshot.endpoint_ready = false;
            self.snapshot.secondary_core_running = false;
            self.snapshot.secondary_core_listeners = 0;
        }

        async fn refresh_install_status(&mut self, force: bool) {
            if !force
                && self
                    .install_checked_at
                    .is_some_and(|instant| instant.elapsed() < Duration::from_secs(3))
            {
                return;
            }
            let own_pid = self.cli.own_pid();
            if let Ok(status) = tokio::task::spawn_blocking(move || detect_install(own_pid)).await {
                self.snapshot.proxybridge = status;
                self.install_checked_at = Some(Instant::now());
            }
        }

        async fn tick(&mut self) -> Result<()> {
            self.snapshot.tun_conflict = tun_active().await;
            self.refresh_install_status(false).await;

            if self
                .system_proxy_checked_at
                .is_none_or(|time| time.elapsed() >= Duration::from_secs(3))
            {
                self.system_proxy_checked_at = Some(Instant::now());
                self.snapshot.system_proxy = Config::verge().await.data_arc().enable_system_proxy.unwrap_or(false)
                    || sysproxy::Sysproxy::get_system_proxy().is_ok_and(|proxy| proxy.enable)
                    || sysproxy::Autoproxy::get_auto_proxy().is_ok_and(|proxy| proxy.enable);
            }

            let has_rules = self
                .stored
                .settings
                .rules
                .iter()
                .any(|rule| rule.enabled && rule.action != Action::Direct);

            if !self.stored.settings.enabled || !has_rules || self.snapshot.tun_conflict {
                self.stop_all().await;
                self.snapshot.error = None;
                self.snapshot.recent_logs = self.cli.recent_logs();
                return Ok(());
            }

            if !self.snapshot.proxybridge.installed {
                self.stop_all().await;
                self.snapshot.error =
                    Some("ProxyBridge.app is not installed in /Applications. Download and install it first.".into());
                return Ok(());
            }

            if self.snapshot.proxybridge.gui_running {
                self.stop_all().await;
                self.snapshot.error = Some(
                    "ProxyBridge GUI is currently running. Quit ProxyBridge first so Clash Verge can drive it.".into(),
                );
                return Ok(());
            }

            let runtime_arc = Config::runtime().await.data_arc();
            let runtime_config = runtime_arc.config.as_ref().cloned();
            drop(runtime_arc);

            let main_endpoint = extract_main_endpoint(runtime_config.as_ref());
            let main_port = main_endpoint.as_ref().map(|endpoint| endpoint.port);

            if self
                .probe
                .as_ref()
                .is_none_or(|(last, time, _)| last != &main_port || time.elapsed() >= Duration::from_secs(3))
            {
                let ready = if let Some(endpoint) = &main_endpoint {
                    matches!(
                        timeout(
                            Duration::from_millis(450),
                            socks_ready(endpoint.port, &endpoint.user, &endpoint.password)
                        )
                        .await,
                        Ok(Ok(true))
                    )
                } else {
                    false
                };
                self.probe = Some((main_port, Instant::now(), ready));
            }
            let main_ready = self.probe.as_ref().is_some_and(|(_, _, ready)| *ready);

            let required_routes = collect_required_routes(&self.stored.settings);
            let mut avoid_ports = BTreeSet::new();
            if let Some(main) = &main_endpoint {
                for &port in &main.bypass_ports {
                    avoid_ports.insert(port);
                }
                avoid_ports.insert(main.port);
            }
            let allocated_ports = self.secondary.ensure_ports(&required_routes, &avoid_ports)?;
            let plan = build_plan(
                &self.stored.settings,
                runtime_config.as_ref(),
                main_endpoint.as_ref(),
                &allocated_ports,
            )?;

            if plan.needs_secondary_core {
                if let Some(yaml) = &plan.secondary_config_yaml {
                    let ports: Vec<u16> = plan.secondary_listeners.iter().map(|item| item.port).collect();
                    self.secondary.sync(yaml, &ports).await?;
                }
            } else {
                self.secondary.stop();
                self.secondary.clear_ports();
            }

            let binary_path = self
                .snapshot
                .proxybridge
                .binary_path
                .clone()
                .context("ProxyBridge binary path is unavailable")?;
            self.cli.apply(&binary_path, &plan.profile_json).await?;

            self.snapshot.running = self.cli.is_running();
            self.snapshot.endpoint_ready = main_ready || self.secondary.is_running();
            self.snapshot.secondary_core_running = self.secondary.is_running();
            self.snapshot.secondary_core_listeners = self.secondary.listener_count();
            self.snapshot.recent_logs = self.cli.recent_logs();
            self.snapshot.error = self.cli.last_error();
            Ok(())
        }
    }

    pub async fn tun_conflict() -> bool {
        STATE
            .lock()
            .await
            .as_ref()
            .is_some_and(|state| state.stored.settings.enabled)
    }

    pub async fn view() -> Result<Value> {
        let runtime_arc = Config::runtime().await.data_arc();
        let routing_options = extract_routing_options(runtime_arc.config.as_ref());
        drop(runtime_arc);

        let mut guard = STATE.lock().await;
        let state = load(&mut guard).await?;
        state.refresh_install_status(true).await;
        state.snapshot.tun_conflict = tun_active().await;
        state.snapshot.recent_logs = state.cli.recent_logs();
        let view = View {
            settings: state.stored.settings.clone(),
            stats: state.snapshot.clone(),
            routing_options,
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
            validate_settings(&mut settings, &mut stored.last_id)?;
            stored.settings = settings;
            save(&stored).await?;
            state.stored = stored;
            if let Err(error) = state.tick().await {
                state.snapshot.error = Some(format!("{error:#}"));
                state.stop_all().await;
            }
        }
        start_monitor();
        let _ = crate::core::tray::Tray::global().update_menu().await;
        view().await
    }

    pub async fn apps() -> Result<Value> {
        Ok(serde_json::to_value(
            tokio::task::spawn_blocking(apps::installed_apps).await?,
        )?)
    }

    pub async fn tray_enabled() -> bool {
        let mut guard = STATE.lock().await;
        load(&mut guard).await.is_ok_and(|state| state.stored.settings.enabled)
    }

    pub async fn toggle_tray() -> Result<()> {
        let _configuration = Config::lock_config_write().await;
        let mut guard = STATE.lock().await;
        let state = load(&mut guard).await?;
        let mut stored = state.stored.clone();
        let enabled = !stored.settings.enabled;
        ensure!(
            !enabled || !tun_active().await,
            "Turn off TUN before enabling application proxy"
        );
        stored.settings.enabled = enabled;
        save(&stored).await?;
        state.stored = stored;
        if let Err(error) = state.tick().await {
            state.snapshot.error = Some(format!("{error:#}"));
            state.stop_all().await;
        }
        start_monitor();
        Ok(())
    }

    pub async fn shutdown() {
        let mut guard = STATE.lock().await;
        if let Some(state) = guard.as_mut() {
            state.stop_all().await;
        }
    }

    pub fn start_monitor() {
        STARTED.get_or_init(|| {
            tauri::async_runtime::spawn(async {
                while !Handle::global().is_exiting() {
                    let interval = {
                        let mut guard = STATE.lock().await;
                        if let Ok(state) = load(&mut guard).await {
                            if let Err(error) = state.tick().await {
                                state.snapshot.error = Some(format!("{error:#}"));
                                state.stop_all().await;
                            }
                            if state.stored.settings.enabled { 1500 } else { 2500 }
                        } else {
                            2500
                        }
                    };
                    sleep(Duration::from_millis(interval)).await;
                }
            });
        });
    }
}

#[cfg(all(target_os = "macos", feature = "proxybridge-macos"))]
pub use runtime::{apps, save_settings, shutdown, start_monitor, toggle_tray, tray_enabled, tun_conflict, view};
