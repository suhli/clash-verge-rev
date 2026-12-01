use super::planner::RouteKey;
use crate::{
    config::Config,
    core::{handle::Handle, runtime_bundle::GEO_ASSETS},
    utils::dirs,
};
use anyhow::{Context as _, Result, bail};
use clash_verge_logging::{Type, logging};
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::TcpListener,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tauri_plugin_shell::{ShellExt as _, process::CommandChild};
use tokio::{net::TcpStream, time::sleep};

const SECONDARY_DIR_NAME: &str = "application-proxy-core";
const SECONDARY_CONFIG_NAME: &str = "config.yaml";

#[derive(Default)]
pub struct SecondaryCore {
    child: Option<CommandChild>,
    exited: Option<Arc<AtomicBool>>,
    config_hash: Option<String>,
    ports: BTreeMap<RouteKey, u16>,
}

impl SecondaryCore {
    pub fn ensure_ports(&mut self, routes: &[RouteKey], avoid: &BTreeSet<u16>) -> Result<BTreeMap<RouteKey, u16>> {
        self.ports
            .retain(|route, port| routes.contains(route) && !avoid.contains(port));
        let mut used: BTreeSet<u16> = avoid.iter().copied().chain(self.ports.values().copied()).collect();
        for route in routes {
            if !self.ports.contains_key(route) {
                let port = allocate_free_port(&used)?;
                used.insert(port);
                self.ports.insert(route.clone(), port);
            }
        }
        Ok(self.ports.clone())
    }

    pub fn is_running(&self) -> bool {
        self.child.is_some() && self.exited.as_ref().is_some_and(|flag| !flag.load(Ordering::Acquire))
    }

    pub fn listener_count(&self) -> usize {
        if self.is_running() { self.ports.len() } else { 0 }
    }

    pub async fn sync(&mut self, yaml: &str, ports: &[u16]) -> Result<()> {
        let hash = sha256_hex(yaml.as_bytes());
        if self.is_running() && self.config_hash.as_deref() == Some(hash.as_str()) {
            return Ok(());
        }

        self.stop();

        let main_dir = dirs::app_home_dir()?;
        let secondary_dir = main_dir.join(SECONDARY_DIR_NAME);
        tokio::fs::create_dir_all(&secondary_dir)
            .await
            .context("Failed to create secondary Mihomo data directory")?;
        ensure_geo_assets(&main_dir, &secondary_dir);

        let config_path = secondary_dir.join(SECONDARY_CONFIG_NAME);
        tokio::fs::write(&config_path, yaml)
            .await
            .context("Failed to write secondary Mihomo configuration")?;

        let clash_core = Config::verge().await.latest_arc().get_valid_clash_core();
        let app_handle = Handle::app_handle();
        let command = app_handle
            .shell()
            .sidecar(clash_core.as_str())
            .map_err(|error| anyhow::anyhow!("Failed to locate Mihomo sidecar {clash_core:?}: {error:#}"))?
            .args([
                "-d",
                dirs::path_to_str(&secondary_dir)?,
                "-f",
                dirs::path_to_str(&config_path)?,
            ]);

        let (mut rx, child) = command
            .spawn()
            .map_err(|error| anyhow::anyhow!("Failed to start secondary Mihomo core: {error:#}"))?;
        let exited = Arc::new(AtomicBool::new(false));
        let exited_flag = Arc::clone(&exited);
        let pid = child.pid();

        tauri::async_runtime::spawn(async move {
            while let Some(event) = rx.recv().await {
                match event {
                    tauri_plugin_shell::process::CommandEvent::Stdout(line)
                    | tauri_plugin_shell::process::CommandEvent::Stderr(line) => {
                        let text = String::from_utf8_lossy(&line);
                        logging!(debug, Type::Core, "[secondary-core:{pid}] {}", text.trim_end());
                    }
                    tauri_plugin_shell::process::CommandEvent::Terminated(term) => {
                        exited_flag.store(true, Ordering::Release);
                        logging!(
                            info,
                            Type::Core,
                            "[secondary-core:{pid}] terminated (code={:?}, signal={:?})",
                            term.code,
                            term.signal
                        );
                        break;
                    }
                    _ => {}
                }
            }
            exited_flag.store(true, Ordering::Release);
        });

        self.child = Some(child);
        self.exited = Some(exited);
        self.config_hash = Some(hash);

        if let Err(error) = wait_listeners_ready(ports, self.exited.as_ref()).await {
            self.stop();
            return Err(error);
        }

        Ok(())
    }

    pub fn stop(&mut self) {
        if let Some(child) = self.child.take()
            && let Err(error) = child.kill()
        {
            logging!(warn, Type::Core, "Failed to stop secondary Mihomo core: {error:#}");
        }
        self.exited = None;
        self.config_hash = None;
    }

    pub fn clear_ports(&mut self) {
        self.ports.clear();
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn allocate_free_port(avoid: &BTreeSet<u16>) -> Result<u16> {
    for _ in 0..32 {
        let listener = TcpListener::bind(("127.0.0.1", 0)).context("Failed to allocate local listener port")?;
        let port = listener.local_addr()?.port();
        drop(listener);
        if port != 0 && !avoid.contains(&port) {
            return Ok(port);
        }
    }
    bail!("Unable to find a free localhost port for secondary Mihomo listener")
}

fn ensure_geo_assets(main_dir: &Path, secondary_dir: &Path) {
    for asset in GEO_ASSETS {
        let source = main_dir.join(asset);
        let destination = secondary_dir.join(asset);
        if source.exists() && !destination.exists() {
            let _ = std::os::unix::fs::symlink(&source, &destination);
        }
    }
}

async fn wait_listeners_ready(ports: &[u16], exited: Option<&Arc<AtomicBool>>) -> Result<()> {
    for _ in 0..40 {
        if exited.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            bail!("Secondary Mihomo instance exited before listeners became ready");
        }
        let mut all_ready = true;
        for &port in ports {
            let connected = matches!(
                tokio::time::timeout(Duration::from_millis(150), TcpStream::connect(("127.0.0.1", port))).await,
                Ok(Ok(_))
            );
            if !connected {
                all_ready = false;
                break;
            }
        }
        if all_ready {
            return Ok(());
        }
        sleep(Duration::from_millis(100)).await;
    }
    bail!("Timed out waiting for secondary Mihomo listeners to start")
}
