use super::model::{PROXYBRIDGE_DOWNLOAD_URL, ProxyBridgeInstallStatus};
use anyhow::{Context as _, Result, bail};
use parking_lot::Mutex;
use std::{collections::VecDeque, path::Path, process::Stdio, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader},
    process::{Child, Command},
    time::timeout,
};

const DEFAULT_APP_BINARY: &str = "/Applications/ProxyBridge.app/Contents/MacOS/ProxyBridge";
const DEFAULT_INFO_PLIST: &str = "/Applications/ProxyBridge.app/Contents/Info.plist";
const MAX_LOG_LINES: usize = 60;

pub fn detect_install(own_pid: Option<u32>) -> ProxyBridgeInstallStatus {
    let binary = Path::new(DEFAULT_APP_BINARY);
    let installed = binary.is_file();
    if !installed {
        return ProxyBridgeInstallStatus {
            installed: false,
            binary_path: None,
            version: None,
            gui_running: false,
            download_url: PROXYBRIDGE_DOWNLOAD_URL.into(),
        };
    }

    let version = read_bundle_version(Path::new(DEFAULT_INFO_PLIST));
    let gui_running = is_gui_running(own_pid);

    ProxyBridgeInstallStatus {
        installed: true,
        binary_path: Some(DEFAULT_APP_BINARY.into()),
        version,
        gui_running,
        download_url: PROXYBRIDGE_DOWNLOAD_URL.into(),
    }
}

fn read_bundle_version(plist_path: &Path) -> Option<String> {
    if !plist_path.is_file() {
        return None;
    }
    let output = std::process::Command::new("/usr/bin/plutil")
        .args(["-convert", "json", "-o", "-"])
        .arg(plist_path)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    value
        .get("CFBundleShortVersionString")
        .and_then(serde_json::Value::as_str)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn is_gui_running(own_pid: Option<u32>) -> bool {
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
}

impl CliRunner {
    pub fn own_pid(&self) -> Option<u32> {
        self.child.as_ref().and_then(Child::id)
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
                false
            }
        }
    }

    pub fn recent_logs(&self) -> Vec<String> {
        self.logs.lock().iter().cloned().collect()
    }

    pub fn last_error(&self) -> Option<String> {
        self.last_error.lock().clone()
    }

    pub async fn apply(&mut self, binary_path: &str, profile_json: &str) -> Result<()> {
        if self.is_running() && self.applied_profile.as_deref() == Some(profile_json) {
            return Ok(());
        }

        self.stop().await;
        *self.last_error.lock() = None;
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
            spawn_log_reader(stdout, Arc::clone(&self.logs), Arc::clone(&self.last_error));
        }
        if let Some(stderr) = child.stderr.take() {
            spawn_log_reader(stderr, Arc::clone(&self.logs), Arc::clone(&self.last_error));
        }

        // Wait briefly to catch immediate CLI validation/lock errors (e.g., GUI running).
        tokio::time::sleep(Duration::from_millis(250)).await;
        if let Ok(Some(status)) = child.try_wait() {
            let detail = self
                .last_error()
                .unwrap_or_else(|| format!("ProxyBridge CLI exited immediately with status {status}"));
            bail!("{detail}");
        }

        self.child = Some(child);
        self.applied_profile = Some(profile_json.to_owned());
        Ok(())
    }

    pub async fn stop(&mut self) {
        let Some(mut child) = self.child.take() else {
            self.applied_profile = None;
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
    }
}

fn spawn_log_reader<R>(reader: R, logs: Arc<Mutex<VecDeque<String>>>, last_error: Arc<Mutex<Option<String>>>)
where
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
            let mut guard = logs.lock();
            if guard.len() >= MAX_LOG_LINES {
                guard.pop_front();
            }
            guard.push_back(trimmed);
        }
    });
}
