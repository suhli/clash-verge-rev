use super::{
    dependency::{
        classify_cli_output_line, compute_health_status, detect_system_extension_status, is_compatible_version_str,
        verify_installed_app_signature,
    },
    model::{
        CliLifecyclePhase, DependencyHealthStatus, ExtensionAuthStatus, PROXYBRIDGE_BUNDLE_ID,
        PROXYBRIDGE_DOWNLOAD_URL, PROXYBRIDGE_MAX_COMPATIBLE_MAJOR, PROXYBRIDGE_MIN_COMPATIBLE_VERSION,
        ProxyBridgeInstallStatus,
    },
};
use anyhow::{Context as _, Result, bail};
use parking_lot::Mutex;
use std::{collections::VecDeque, path::Path, process::Stdio, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader},
    process::{Child, Command},
    time::timeout,
};

pub const DEFAULT_APP_BUNDLE: &str = "/Applications/ProxyBridge.app";
const DEFAULT_APP_BINARY: &str = "/Applications/ProxyBridge.app/Contents/MacOS/ProxyBridge";
const DEFAULT_INFO_PLIST: &str = "/Applications/ProxyBridge.app/Contents/Info.plist";
const MAX_LOG_LINES: usize = 60;

pub fn detect_install(own_pid: Option<u32>) -> ProxyBridgeInstallStatus {
    detect_install_with_options(own_pid, false)
}

pub fn detect_install_with_options(own_pid: Option<u32>, force_verify: bool) -> ProxyBridgeInstallStatus {
    let binary = Path::new(DEFAULT_APP_BINARY);
    let installed = binary.is_file();
    if !installed {
        return ProxyBridgeInstallStatus {
            installed: false,
            binary_path: None,
            version: None,
            gui_running: false,
            download_url: PROXYBRIDGE_DOWNLOAD_URL.into(),
            status: DependencyHealthStatus::NotInstalled,
            compatible: false,
            min_compatible_version: PROXYBRIDGE_MIN_COMPATIBLE_VERSION.into(),
            max_compatible_major: PROXYBRIDGE_MAX_COMPATIBLE_MAJOR,
            signature_valid: false,
            signature_team_id: None,
            signature_authority: None,
            signature_error: None,
            extension_status: ExtensionAuthStatus::Unknown,
            extension_detail: None,
            cli_phase: CliLifecyclePhase::Stopped,
        };
    }

    let (version, bundle_id) = read_bundle_metadata(Path::new(DEFAULT_INFO_PLIST));
    let gui_running = is_gui_running(own_pid);
    let compatible = version.as_deref().is_some_and(is_compatible_version_str);

    let mut sig = verify_installed_app_signature(Path::new(DEFAULT_APP_BUNDLE), force_verify);
    if sig.valid && bundle_id.as_deref() != Some(PROXYBRIDGE_BUNDLE_ID) {
        sig.valid = false;
        sig.error = Some(format!(
            "Unexpected bundle identifier {:?}; expected {PROXYBRIDGE_BUNDLE_ID}",
            bundle_id
        ));
    }

    let (extension_status, extension_detail) = detect_system_extension_status();
    let status = compute_health_status(
        true,
        compatible,
        sig.valid,
        extension_status,
        CliLifecyclePhase::Stopped,
        gui_running,
        false,
    );

    ProxyBridgeInstallStatus {
        installed: true,
        binary_path: Some(DEFAULT_APP_BINARY.into()),
        version,
        gui_running,
        download_url: PROXYBRIDGE_DOWNLOAD_URL.into(),
        status,
        compatible,
        min_compatible_version: PROXYBRIDGE_MIN_COMPATIBLE_VERSION.into(),
        max_compatible_major: PROXYBRIDGE_MAX_COMPATIBLE_MAJOR,
        signature_valid: sig.valid,
        signature_team_id: sig.team_id,
        signature_authority: sig.authority,
        signature_error: sig.error,
        extension_status,
        extension_detail,
        cli_phase: CliLifecyclePhase::Stopped,
    }
}

fn read_bundle_metadata(plist_path: &Path) -> (Option<String>, Option<String>) {
    if !plist_path.is_file() {
        return (None, None);
    }
    let Ok(output) = std::process::Command::new("/usr/bin/plutil")
        .args(["-convert", "json", "-o", "-"])
        .arg(plist_path)
        .output()
    else {
        return (None, None);
    };
    if !output.status.success() {
        return (None, None);
    }
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&output.stdout) else {
        return (None, None);
    };
    let version = value
        .get("CFBundleShortVersionString")
        .and_then(serde_json::Value::as_str)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let bundle_id = value
        .get("CFBundleIdentifier")
        .and_then(serde_json::Value::as_str)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    (version, bundle_id)
}

pub fn is_gui_running(own_pid: Option<u32>) -> bool {
    let Ok(output) = std::process::Command::new("/bin/ps")
        .args(["-axo", "pid=,args="])
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        let trimmed = line.trim();
        let Some((pid_str, args)) = trimmed.split_once(char::is_whitespace) else {
            continue;
        };
        let Ok(pid) = pid_str.trim().parse::<u32>() else {
            continue;
        };
        if own_pid == Some(pid) {
            continue;
        }
        if args.contains(DEFAULT_APP_BINARY) && !args.contains("--cli") {
            return true;
        }
    }
    false
}

#[derive(Default)]
pub struct CliRunner {
    child: Option<Child>,
    applied_profile: Option<String>,
    logs: Arc<Mutex<VecDeque<String>>>,
    last_error: Arc<Mutex<Option<String>>>,
    phase: Arc<Mutex<CliLifecyclePhase>>,
}

impl CliRunner {
    pub fn own_pid(&self) -> Option<u32> {
        self.child.as_ref().and_then(Child::id)
    }

    pub fn phase(&self) -> CliLifecyclePhase {
        *self.phase.lock()
    }

    pub fn is_running(&mut self) -> bool {
        let Some(child) = self.child.as_mut() else {
            return false;
        };
        match child.try_wait() {
            Ok(None) => true,
            Ok(Some(_)) | Err(_) => {
                self.child = None;
                self.applied_profile = None;
                let next_phase = if self.last_error.lock().is_some() {
                    CliLifecyclePhase::Error
                } else {
                    CliLifecyclePhase::Stopped
                };
                let mut phase = self.phase.lock();
                if *phase != CliLifecyclePhase::NeedsReboot {
                    *phase = next_phase;
                }
                drop(phase);
                false
            }
        }
    }

    pub fn is_active(&mut self) -> bool {
        self.is_running() && self.phase() == CliLifecyclePhase::Active
    }

    pub fn recent_logs(&self) -> Vec<String> {
        self.logs.lock().iter().cloned().collect()
    }

    pub fn last_error(&self) -> Option<String> {
        self.last_error.lock().clone()
    }

    pub fn clear_error(&self) {
        *self.last_error.lock() = None;
        let mut phase = self.phase.lock();
        if *phase == CliLifecyclePhase::Error {
            *phase = CliLifecyclePhase::Stopped;
        }
    }

    pub async fn apply(&mut self, binary_path: &str, profile_json: &str) -> Result<()> {
        if self.is_running() && self.applied_profile.as_deref() == Some(profile_json) {
            return Ok(());
        }

        self.stop().await;
        *self.last_error.lock() = None;
        *self.phase.lock() = CliLifecyclePhase::Starting;
        self.logs.lock().clear();

        let mut child = Command::new(binary_path)
            .args(["--cli", "--profile", "-", "--verbose", "2"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("Failed to launch ProxyBridge CLI at {binary_path}"))?;

        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(profile_json.as_bytes())
                .await
                .context("Failed to send profile JSON to ProxyBridge CLI")?;
            stdin.shutdown().await.ok();
        }

        if let Some(stdout) = child.stdout.take() {
            spawn_log_reader(
                stdout,
                Arc::clone(&self.logs),
                Arc::clone(&self.last_error),
                Arc::clone(&self.phase),
            );
        }
        if let Some(stderr) = child.stderr.take() {
            spawn_log_reader(
                stderr,
                Arc::clone(&self.logs),
                Arc::clone(&self.last_error),
                Arc::clone(&self.phase),
            );
        }

        // Wait briefly to catch immediate CLI validation/lock errors (e.g., GUI running).
        tokio::time::sleep(Duration::from_millis(250)).await;
        if let Ok(Some(status)) = child.try_wait() {
            let detail = self
                .last_error()
                .unwrap_or_else(|| format!("ProxyBridge CLI exited immediately with status {status}"));
            {
                let mut phase = self.phase.lock();
                if *phase != CliLifecyclePhase::NeedsReboot {
                    *phase = CliLifecyclePhase::Error;
                }
            }
            bail!("{detail}");
        }

        self.child = Some(child);
        self.applied_profile = Some(profile_json.to_owned());
        Ok(())
    }

    pub async fn stop(&mut self) {
        let Some(mut child) = self.child.take() else {
            self.applied_profile = None;
            *self.phase.lock() = CliLifecyclePhase::Stopped;
            return;
        };
        if let Some(pid) = child.id() {
            // SIGINT lets ProxyBridge CLI clear NE rules and stop the tunnel cleanly.
            unsafe {
                let _ = libc::kill(pid as libc::pid_t, libc::SIGINT);
            }
            if timeout(Duration::from_secs(2), child.wait()).await.is_err() {
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
        } else {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        self.applied_profile = None;
        *self.phase.lock() = CliLifecyclePhase::Stopped;
    }
}

fn spawn_log_reader<R>(
    reader: R,
    logs: Arc<Mutex<VecDeque<String>>>,
    last_error: Arc<Mutex<Option<String>>>,
    phase: Arc<Mutex<CliLifecyclePhase>>,
) where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tauri::async_runtime::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed = line.trim().to_owned();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix("ERROR:") {
                *last_error.lock() = Some(rest.trim().to_owned());
            }
            if let Some(next_phase) = classify_cli_output_line(&trimmed) {
                *phase.lock() = next_phase;
            }
            let mut guard = logs.lock();
            if guard.len() >= MAX_LOG_LINES {
                guard.pop_front();
            }
            guard.push_back(trimmed);
        }
    });
}
