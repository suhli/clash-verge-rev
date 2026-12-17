use super::model::{
    CliLifecyclePhase, CompatibleReleaseInfo, DependencyHealthStatus, ExtensionAuthStatus, PROXYBRIDGE_BUNDLE_ID,
    PROXYBRIDGE_EXTENSION_ID, PROXYBRIDGE_MAX_COMPATIBLE_MAJOR, PROXYBRIDGE_TEAM_ID,
};
use anyhow::{Result, bail, ensure};
use serde::Deserialize;
use std::fmt;

pub const PROXYBRIDGE_RELEASES_API_URL: &str =
    "https://api.github.com/repos/InterceptSuite/ProxyBridge/releases?per_page=30";
const TRUSTED_DOWNLOAD_URL_PREFIX: &str = "https://github.com/InterceptSuite/ProxyBridge/releases/download/";
const MIN_COMPATIBLE_SEMVER: SemVer = SemVer::new(4, 1, 0);
const EXPECTED_INSTALLER_AUTHORITY_PREFIX: &str = "Developer ID Installer:";
const EXPECTED_APP_AUTHORITY_PREFIX: &str = "Developer ID Application:";
const EXPECTED_DEV_ID_CA: &str = "Developer ID Certification Authority";
const EXPECTED_APPLE_ROOT_CA: &str = "Apple Root CA";

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl SemVer {
    pub const fn new(major: u64, minor: u64, patch: u64) -> Self {
        Self { major, minor, patch }
    }
}

impl fmt::Display for SemVer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// Parses a release version from strings like `4.3.0`, `v4.3.0_Macos`, or `v3.0`.
/// Pre-release tags (`alpha`, `beta`, `rc`) are rejected so only stable official releases match.
pub fn parse_semver(raw: &str) -> Option<SemVer> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if ["alpha", "beta", "rc", "nightly", "dev"]
        .iter()
        .any(|marker| lower.contains(marker))
    {
        return None;
    }

    let stripped = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    let core = stripped
        .split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .next()
        .unwrap_or("");
    if core.is_empty() {
        return None;
    }

    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = match parts.next() {
        Some(part) => part.parse::<u64>().ok()?,
        None => 0,
    };
    if parts.next().is_some() {
        return None;
    }
    Some(SemVer::new(major, minor, patch))
}

pub fn is_compatible_version(version: SemVer) -> bool {
    version >= MIN_COMPATIBLE_SEMVER && version.major <= PROXYBRIDGE_MAX_COMPATIBLE_MAJOR
}

pub fn is_compatible_version_str(raw: &str) -> bool {
    parse_semver(raw).is_some_and(is_compatible_version)
}

pub fn is_newer_compatible_version(installed: Option<&str>, candidate: &str) -> bool {
    let Some(candidate_ver) = parse_semver(candidate) else {
        return false;
    };
    if !is_compatible_version(candidate_ver) {
        return false;
    }
    match installed.and_then(parse_semver) {
        Some(current_ver) => candidate_ver > current_ver,
        None => true,
    }
}

pub fn extract_sha256_digest(digest: Option<&str>) -> Option<String> {
    let raw = digest?.trim();
    let hex = raw
        .strip_prefix("sha256:")
        .or_else(|| raw.strip_prefix("SHA256:"))
        .unwrap_or(raw)
        .trim();
    if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(hex.to_ascii_lowercase())
    } else {
        None
    }
}

fn extract_sha256_from_body(body: Option<&str>, asset_name: &str) -> Option<String> {
    let body = body?;
    let target = asset_name.to_ascii_lowercase();
    for line in body.lines() {
        if !line.to_ascii_lowercase().contains(&target) {
            continue;
        }
        for token in line.split(|c: char| !c.is_ascii_hexdigit()) {
            if token.len() == 64 {
                return Some(token.to_ascii_lowercase());
            }
        }
    }
    None
}

#[derive(Clone, Debug, Deserialize)]
pub struct GitHubRelease {
    pub tag_name: String,
    pub html_url: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub prerelease: bool,
    #[serde(default)]
    pub published_at: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub assets: Vec<GitHubAsset>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct GitHubAsset {
    pub name: String,
    pub browser_download_url: String,
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(default)]
    pub digest: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReleaseSelection {
    pub compatible: Option<CompatibleReleaseInfo>,
    pub latest_incompatible_version: Option<String>,
}

fn asset_arch_priority(asset_name: &str, host_arch: &str) -> Option<u8> {
    let lower = asset_name.to_ascii_lowercase();
    if !lower.ends_with(".pkg") {
        return None;
    }
    if lower.contains("universal") {
        return Some(0);
    }
    let is_arm_asset = lower.contains("arm64") || lower.contains("aarch64") || lower.contains("apple-silicon");
    let is_x64_asset = lower.contains("x86_64") || lower.contains("x64") || lower.contains("intel");
    match host_arch {
        "aarch64" | "arm64" => {
            if is_arm_asset {
                Some(1)
            } else if is_x64_asset {
                None
            } else {
                Some(2)
            }
        }
        "x86_64" | "x64" => {
            if is_x64_asset {
                Some(1)
            } else if is_arm_asset {
                None
            } else {
                Some(2)
            }
        }
        _ => Some(2),
    }
}

fn version_from_release(tag_name: &str, asset_name: &str) -> Option<SemVer> {
    if let Some(rest) = asset_name.split_once("-v").map(|(_, tail)| tail)
        && let Some(ver) = parse_semver(rest)
    {
        return Some(ver);
    }
    parse_semver(tag_name)
}

/// Selects the highest compatible official macOS `.pkg` release rather than blindly taking `latest`.
pub fn select_compatible_release(
    releases: &[GitHubRelease],
    host_arch: &str,
    requested_version: Option<&str>,
) -> ReleaseSelection {
    let requested_semver = requested_version.and_then(parse_semver);
    let mut best_compatible: Option<(SemVer, CompatibleReleaseInfo)> = None;
    let mut best_incompatible: Option<SemVer> = None;

    for release in releases {
        if release.draft || release.prerelease {
            continue;
        }
        let Some(asset) = release
            .assets
            .iter()
            .filter_map(|asset| {
                if !asset.browser_download_url.starts_with(TRUSTED_DOWNLOAD_URL_PREFIX) {
                    return None;
                }
                asset_arch_priority(&asset.name, host_arch).map(|prio| (prio, asset))
            })
            .min_by_key(|(prio, _)| *prio)
            .map(|(_, asset)| asset)
        else {
            continue;
        };

        let Some(version) = version_from_release(&release.tag_name, &asset.name) else {
            continue;
        };

        if !is_compatible_version(version) {
            if version.major > PROXYBRIDGE_MAX_COMPATIBLE_MAJOR && best_incompatible.is_none_or(|prev| version > prev) {
                best_incompatible = Some(version);
            }
            continue;
        }

        if let Some(target) = requested_semver
            && version != target
        {
            continue;
        }

        if best_compatible.as_ref().is_none_or(|(prev, _)| version > *prev) {
            let sha256 = extract_sha256_digest(asset.digest.as_deref())
                .or_else(|| extract_sha256_from_body(release.body.as_deref(), &asset.name));
            best_compatible = Some((
                version,
                CompatibleReleaseInfo {
                    version: version.to_string(),
                    tag: release.tag_name.clone(),
                    asset_name: asset.name.clone(),
                    download_url: asset.browser_download_url.clone(),
                    release_url: release.html_url.clone(),
                    size_bytes: asset.size,
                    sha256,
                    published_at: release.published_at.clone(),
                },
            ));
        }
    }

    ReleaseSelection {
        compatible: best_compatible.map(|(_, info)| info),
        latest_incompatible_version: best_incompatible.map(|ver| ver.to_string()),
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SignatureCheckResult {
    pub valid: bool,
    pub team_id: Option<String>,
    pub authority: Option<String>,
    pub error: Option<String>,
}

pub fn parse_codesign_details(output: &str) -> SignatureCheckResult {
    let mut identifier = None;
    let mut team_id = None;
    let mut authorities = Vec::new();

    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(value) = trimmed.strip_prefix("Identifier=") {
            identifier = Some(value.trim().to_owned());
        } else if let Some(value) = trimmed.strip_prefix("TeamIdentifier=") {
            let value = value.trim();
            if !value.is_empty() && value != "not set" {
                team_id = Some(value.to_owned());
            }
        } else if let Some(value) = trimmed.strip_prefix("Authority=") {
            authorities.push(value.trim().to_owned());
        }
    }

    let primary_authority = authorities.first().cloned();
    if identifier.as_deref() != Some(PROXYBRIDGE_BUNDLE_ID) {
        return SignatureCheckResult {
            valid: false,
            team_id,
            authority: primary_authority,
            error: Some(format!(
                "Unexpected code signing identifier {:?}; expected {PROXYBRIDGE_BUNDLE_ID}",
                identifier
            )),
        };
    }

    if team_id.as_deref() != Some(PROXYBRIDGE_TEAM_ID) {
        return SignatureCheckResult {
            valid: false,
            team_id,
            authority: primary_authority,
            error: Some(format!(
                "Untrusted Apple Developer Team ID; expected {PROXYBRIDGE_TEAM_ID}"
            )),
        };
    }

    let expected_suffix = format!("({PROXYBRIDGE_TEAM_ID})");
    let has_dev_id_app = primary_authority
        .as_deref()
        .is_some_and(|auth| auth.starts_with(EXPECTED_APP_AUTHORITY_PREFIX) && auth.contains(&expected_suffix));
    let has_apple_chain =
        authorities.iter().any(|a| a == EXPECTED_DEV_ID_CA) && authorities.iter().any(|a| a == EXPECTED_APPLE_ROOT_CA);

    if !has_dev_id_app || !has_apple_chain {
        return SignatureCheckResult {
            valid: false,
            team_id,
            authority: primary_authority,
            error: Some("ProxyBridge.app is not signed with a trusted Apple Developer ID Application chain".into()),
        };
    }

    SignatureCheckResult {
        valid: true,
        team_id,
        authority: primary_authority,
        error: None,
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PkgSignatureInfo {
    pub authority: String,
    pub team_id: String,
}

pub fn parse_pkgutil_signature(output: &str) -> Result<PkgSignatureInfo> {
    let lower = output.to_ascii_lowercase();
    ensure!(
        lower.contains("signed by a developer certificate issued by apple for distribution"),
        "Package signature is not a trusted Apple Developer ID distribution signature"
    );

    let expected_suffix = format!("({PROXYBRIDGE_TEAM_ID})");
    let mut installer_authority = None;
    let mut has_dev_id_ca = false;
    let mut has_apple_root = false;

    for line in output.lines() {
        let trimmed = line.trim();
        let entry = trimmed
            .split_once('.')
            .filter(|(prefix, _)| prefix.chars().all(|c| c.is_ascii_digit()))
            .map_or(trimmed, |(_, rest)| rest.trim());

        if installer_authority.is_none()
            && entry.starts_with(EXPECTED_INSTALLER_AUTHORITY_PREFIX)
            && entry.contains(&expected_suffix)
        {
            installer_authority = Some(entry.to_owned());
        } else if entry == EXPECTED_DEV_ID_CA {
            has_dev_id_ca = true;
        } else if entry == EXPECTED_APPLE_ROOT_CA {
            has_apple_root = true;
        }
    }

    let Some(authority) = installer_authority else {
        bail!("Package signer does not match expected official Apple Developer Team ID ({PROXYBRIDGE_TEAM_ID})");
    };
    ensure!(
        has_dev_id_ca && has_apple_root,
        "Package certificate chain is missing Apple Developer ID Certification Authority or Apple Root CA"
    );

    Ok(PkgSignatureInfo {
        authority,
        team_id: PROXYBRIDGE_TEAM_ID.into(),
    })
}

pub fn parse_spctl_install_assessment(output: &str) -> Result<()> {
    let lower = output.to_ascii_lowercase();
    ensure!(
        lower.contains("accepted") && lower.contains("notarized developer id"),
        "Package failed macOS Gatekeeper / Apple notarization verification"
    );
    Ok(())
}

pub fn parse_systemextensionsctl_output(output: &str) -> (ExtensionAuthStatus, Option<String>) {
    let mut matching_states = Vec::new();

    for line in output.lines() {
        if !line.contains(PROXYBRIDGE_EXTENSION_ID) {
            continue;
        }
        if !line.contains(PROXYBRIDGE_TEAM_ID) {
            continue;
        }
        let state = line
            .find('[')
            .and_then(|start| line[start..].find(']').map(|end| &line[start..=start + end]))
            .map(str::to_owned);
        matching_states.push(state.unwrap_or_else(|| line.trim().to_owned()));
    }

    if matching_states.is_empty() {
        return (ExtensionAuthStatus::NotApproved, None);
    }

    if let Some(enabled) = matching_states
        .iter()
        .find(|state| state.to_ascii_lowercase().contains("activated enabled"))
    {
        return (ExtensionAuthStatus::Authorized, Some(enabled.clone()));
    }
    if let Some(waiting) = matching_states
        .iter()
        .find(|state| state.to_ascii_lowercase().contains("waiting for user"))
    {
        return (ExtensionAuthStatus::WaitingForApproval, Some(waiting.clone()));
    }
    if let Some(reboot) = matching_states.iter().find(|state| {
        let lower = state.to_ascii_lowercase();
        lower.contains("reboot") || lower.contains("waiting for upgrade")
    }) {
        return (ExtensionAuthStatus::NeedsReboot, Some(reboot.clone()));
    }

    (ExtensionAuthStatus::NotApproved, matching_states.into_iter().next())
}

pub fn classify_cli_output_line(line: &str) -> Option<CliLifecyclePhase> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("will finish activating the system extension after a restart") {
        return Some(CliLifecyclePhase::NeedsReboot);
    }
    if trimmed.starts_with("ERROR:") {
        return Some(CliLifecyclePhase::Error);
    }
    if lower.contains("extension: waiting for your approval") {
        return Some(CliLifecyclePhase::WaitingExtensionApproval);
    }
    if lower.contains("network configuration: setting up") {
        return Some(CliLifecyclePhase::WaitingNetworkPermission);
    }
    if lower.contains("redirecting traffic.") || (trimmed.starts_with("Profile ") && lower.contains("rules applied")) {
        return Some(CliLifecyclePhase::Active);
    }
    if lower.contains("extension: activating") {
        return Some(CliLifecyclePhase::Starting);
    }
    None
}

pub const fn merge_extension_status(
    system_status: ExtensionAuthStatus,
    cli_phase: CliLifecyclePhase,
) -> ExtensionAuthStatus {
    match cli_phase {
        CliLifecyclePhase::Active => ExtensionAuthStatus::Authorized,
        CliLifecyclePhase::WaitingExtensionApproval => ExtensionAuthStatus::WaitingForApproval,
        CliLifecyclePhase::WaitingNetworkPermission => ExtensionAuthStatus::WaitingNetworkPermission,
        CliLifecyclePhase::NeedsReboot => ExtensionAuthStatus::NeedsReboot,
        CliLifecyclePhase::Stopped | CliLifecyclePhase::Starting | CliLifecyclePhase::Error => system_status,
    }
}

pub const fn compute_health_status(
    installed: bool,
    compatible: bool,
    signature_valid: bool,
    extension_status: ExtensionAuthStatus,
    cli_phase: CliLifecyclePhase,
    gui_running: bool,
    has_runtime_error: bool,
) -> DependencyHealthStatus {
    if !installed {
        return DependencyHealthStatus::NotInstalled;
    }
    if !compatible {
        return DependencyHealthStatus::IncompatibleVersion;
    }
    if !signature_valid {
        return DependencyHealthStatus::InvalidSignature;
    }
    let effective_ext = merge_extension_status(extension_status, cli_phase);
    match effective_ext {
        ExtensionAuthStatus::NotApproved
        | ExtensionAuthStatus::WaitingForApproval
        | ExtensionAuthStatus::WaitingNetworkPermission
        | ExtensionAuthStatus::NeedsReboot => return DependencyHealthStatus::ExtensionNeedsApproval,
        ExtensionAuthStatus::Authorized | ExtensionAuthStatus::Unknown => {}
    }
    if gui_running || has_runtime_error || matches!(cli_phase, CliLifecyclePhase::Error) {
        return DependencyHealthStatus::RuntimeError;
    }
    DependencyHealthStatus::Ready
}

pub fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

pub fn escape_osascript_string(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(all(target_os = "macos", feature = "proxybridge-macos"))]
mod macos_runtime {
    use super::{
        GitHubRelease, PROXYBRIDGE_RELEASES_API_URL, SignatureCheckResult, escape_osascript_string,
        is_newer_compatible_version, parse_codesign_details, parse_pkgutil_signature, parse_spctl_install_assessment,
        parse_systemextensionsctl_output, select_compatible_release, shell_single_quote,
    };
    use crate::{
        application_proxy::{
            cli::{DEFAULT_APP_BUNDLE, is_gui_running},
            model::{
                CompatibleReleaseInfo, DependencySnapshot, DependencyTaskPhase, ExtensionAuthStatus,
                PROXYBRIDGE_LICENSE_NOTICE, PROXYBRIDGE_PROJECT_URL, VerifiedPackageInfo,
            },
            planner::extract_main_endpoint,
        },
        config::{Config, MixedPort},
        utils::dirs,
    };
    use anyhow::{Context as _, Result, anyhow, bail, ensure};
    use chrono::Utc;
    use clash_verge_logging::{Type, logging};
    use parking_lot::Mutex;
    use reqwest::{
        Client, Proxy,
        header::{ACCEPT, HeaderMap, HeaderValue, USER_AGENT},
    };
    use sha2::{Digest as _, Sha256};
    use std::{
        path::{Path, PathBuf},
        sync::{Arc, OnceLock},
        time::{Duration, SystemTime},
    };
    use tokio::io::AsyncWriteExt as _;
    use tokio_util::sync::CancellationToken;

    const DOWNLOAD_DIR_NAME: &str = "proxybridge-downloads";
    const MAX_PKG_BYTES: u64 = 128 * 1024 * 1024;

    #[derive(Clone)]
    struct CachedSignature {
        mtime: Option<SystemTime>,
        result: SignatureCheckResult,
    }

    static SIGNATURE_CACHE: Mutex<Option<CachedSignature>> = Mutex::new(None);
    static MANAGER: OnceLock<DependencyManager> = OnceLock::new();

    #[derive(Default)]
    struct ManagerInner {
        phase: DependencyTaskPhase,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
        used_proxy: Option<bool>,
        available_release: Option<CompatibleReleaseInfo>,
        verified_package: Option<VerifiedPackageInfo>,
        downloaded_pkg_path: Option<PathBuf>,
        latest_incompatible_version: Option<String>,
        last_checked_at: Option<String>,
        error: Option<String>,
        cancel_token: Option<CancellationToken>,
    }

    pub struct DependencyManager {
        inner: Mutex<ManagerInner>,
    }

    impl DependencyManager {
        pub fn global() -> &'static Self {
            MANAGER.get_or_init(|| Self {
                inner: Mutex::new(ManagerInner::default()),
            })
        }

        pub fn is_installing(&self) -> bool {
            self.inner.lock().phase == DependencyTaskPhase::Installing
        }

        pub fn snapshot(&self, installed_version: Option<&str>) -> DependencySnapshot {
            let guard = self.inner.lock();
            let progress_percent = guard.total_bytes.filter(|&total| total > 0).map(|total| {
                let pct = guard.downloaded_bytes.saturating_mul(100) / total;
                u8::try_from(pct.min(100)).unwrap_or(100)
            });
            let update_available = guard
                .available_release
                .as_ref()
                .is_some_and(|rel| is_newer_compatible_version(installed_version, &rel.version));

            DependencySnapshot {
                phase: guard.phase,
                downloaded_bytes: guard.downloaded_bytes,
                total_bytes: guard.total_bytes,
                progress_percent,
                used_proxy: guard.used_proxy,
                available_release: guard.available_release.clone(),
                verified_package: guard.verified_package.clone(),
                update_available,
                latest_incompatible_version: guard.latest_incompatible_version.clone(),
                last_checked_at: guard.last_checked_at.clone(),
                error: guard.error.clone(),
                project_url: PROXYBRIDGE_PROJECT_URL.into(),
                license_notice: PROXYBRIDGE_LICENSE_NOTICE.into(),
            }
        }

        pub async fn check_update(&self, installed_version: Option<String>) -> Result<DependencySnapshot> {
            {
                let mut guard = self.inner.lock();
                ensure!(
                    !matches!(
                        guard.phase,
                        DependencyTaskPhase::Downloading
                            | DependencyTaskPhase::Verifying
                            | DependencyTaskPhase::Installing
                    ),
                    "A ProxyBridge download or installation is already in progress"
                );
                guard.phase = DependencyTaskPhase::Checking;
                guard.error = None;
            }

            let fetch_result = fetch_compatible_release(None).await;
            let mut guard = self.inner.lock();
            match fetch_result {
                Ok((selection, used_proxy)) => {
                    guard.used_proxy = Some(used_proxy);
                    guard.available_release = selection.compatible;
                    guard.latest_incompatible_version = selection.latest_incompatible_version;
                    guard.last_checked_at = Some(Utc::now().to_rfc3339());
                    if guard.available_release.is_none() {
                        guard.phase = DependencyTaskPhase::Failed;
                        guard.error =
                            Some("No compatible macOS ProxyBridge release (4.1.0 - 4.x) was found on GitHub".into());
                    } else if guard.downloaded_pkg_path.is_some() && guard.verified_package.is_some() {
                        guard.phase = DependencyTaskPhase::AwaitingInstallConfirm;
                    } else {
                        guard.phase = DependencyTaskPhase::Idle;
                    }
                }
                Err(error) => {
                    guard.phase = DependencyTaskPhase::Failed;
                    guard.error = Some(format!("{error:#}"));
                }
            }
            drop(guard);
            Ok(self.snapshot(installed_version.as_deref()))
        }

        pub fn start_download(
            &self,
            requested_version: Option<String>,
            installed_version: Option<String>,
        ) -> Result<DependencySnapshot> {
            let cancel_token = CancellationToken::new();
            let cached_release = {
                let mut guard = self.inner.lock();
                ensure!(
                    !matches!(
                        guard.phase,
                        DependencyTaskPhase::Checking
                            | DependencyTaskPhase::Downloading
                            | DependencyTaskPhase::Verifying
                            | DependencyTaskPhase::Installing
                    ),
                    "A ProxyBridge operation is already in progress"
                );
                if let Some(old_path) = guard.downloaded_pkg_path.take() {
                    let _ = std::fs::remove_file(old_path);
                }
                guard.verified_package = None;
                guard.downloaded_bytes = 0;
                guard.total_bytes = None;
                guard.error = None;
                guard.cancel_token = Some(cancel_token.clone());

                let reusable = guard.available_release.clone().filter(|rel| {
                    requested_version
                        .as_deref()
                        .is_none_or(|req| req.trim_start_matches('v') == rel.version)
                });
                guard.phase = if reusable.is_some() {
                    DependencyTaskPhase::Downloading
                } else {
                    DependencyTaskPhase::Checking
                };
                reusable
            };

            let _ = cleanup_stale_downloads();

            tauri::async_runtime::spawn(Box::pin(async move {
                Self::global()
                    .run_download_and_verify(requested_version, cached_release, cancel_token)
                    .await;
            }));

            Ok(self.snapshot(installed_version.as_deref()))
        }

        async fn run_download_and_verify(
            &self,
            requested_version: Option<String>,
            cached_release: Option<CompatibleReleaseInfo>,
            cancel: CancellationToken,
        ) {
            let release = if let Some(rel) = cached_release {
                rel
            } else {
                let fetched = tokio::select! {
                    () = cancel.cancelled() => {
                        self.mark_cancelled();
                        return;
                    }
                    result = fetch_compatible_release(requested_version.as_deref()) => result,
                };
                match fetched {
                    Ok((selection, used_proxy)) => {
                        let mut guard = self.inner.lock();
                        guard.used_proxy = Some(used_proxy);
                        guard.latest_incompatible_version = selection.latest_incompatible_version;
                        guard.last_checked_at = Some(Utc::now().to_rfc3339());
                        let Some(rel) = selection.compatible else {
                            guard.phase = DependencyTaskPhase::Failed;
                            guard.error = Some(
                                "No compatible macOS ProxyBridge release (4.1.0 - 4.x) was found on GitHub".into(),
                            );
                            guard.cancel_token = None;
                            return;
                        };
                        guard.available_release = Some(rel.clone());
                        guard.phase = DependencyTaskPhase::Downloading;
                        guard.total_bytes = rel.size_bytes;
                        rel
                    }
                    Err(error) => {
                        self.mark_failed(format!("Failed to check ProxyBridge releases: {error:#}"));
                        return;
                    }
                }
            };

            let download_result = download_release_pkg(&release, &cancel, |downloaded, total, used_proxy| {
                let mut guard = self.inner.lock();
                guard.downloaded_bytes = downloaded;
                if total.is_some() {
                    guard.total_bytes = total;
                }
                guard.used_proxy = Some(used_proxy);
            })
            .await;

            let pkg_path = match download_result {
                Ok(path) => path,
                Err(error) if cancel.is_cancelled() => {
                    logging!(info, Type::Core, "ProxyBridge download cancelled: {error:#}");
                    self.mark_cancelled();
                    return;
                }
                Err(error) => {
                    self.mark_failed(format!("Failed to download ProxyBridge installer: {error:#}"));
                    return;
                }
            };

            {
                let mut guard = self.inner.lock();
                guard.phase = DependencyTaskPhase::Verifying;
            }

            let pkg_for_verify = pkg_path.clone();
            let verified = tokio::task::spawn_blocking(move || verify_downloaded_pkg(&pkg_for_verify, &release)).await;

            match verified {
                Ok(Ok(info)) => {
                    if cancel.is_cancelled() {
                        let _ = std::fs::remove_file(&pkg_path);
                        self.mark_cancelled();
                        return;
                    }
                    let mut guard = self.inner.lock();
                    guard.verified_package = Some(info);
                    guard.downloaded_pkg_path = Some(pkg_path);
                    guard.phase = DependencyTaskPhase::AwaitingInstallConfirm;
                    guard.error = None;
                    guard.cancel_token = None;
                }
                Ok(Err(error)) => {
                    let _ = std::fs::remove_file(&pkg_path);
                    self.mark_failed(format!("Package verification failed: {error:#}"));
                }
                Err(error) => {
                    let _ = std::fs::remove_file(&pkg_path);
                    self.mark_failed(format!("Package verification task failed: {error}"));
                }
            }
        }

        pub fn cancel(&self, installed_version: Option<&str>) -> DependencySnapshot {
            let (token, pkg_path) = {
                let mut guard = self.inner.lock();
                if guard.phase == DependencyTaskPhase::Installing {
                    return self.snapshot(installed_version);
                }
                let token = guard.cancel_token.take();
                let pkg_path = guard.downloaded_pkg_path.take();
                guard.verified_package = None;
                guard.downloaded_bytes = 0;
                guard.total_bytes = None;
                guard.error = None;
                guard.phase = if token.is_some() || pkg_path.is_some() {
                    DependencyTaskPhase::Cancelled
                } else {
                    DependencyTaskPhase::Idle
                };
                (token, pkg_path)
            };
            if let Some(token) = token {
                token.cancel();
            }
            if let Some(path) = pkg_path {
                let _ = std::fs::remove_file(path);
            }
            let _ = cleanup_stale_downloads();
            self.snapshot(installed_version)
        }

        pub async fn install_verified_package<FBefore, FutBefore, FAfter, FutAfter>(
            &self,
            before_install: FBefore,
            after_install: FAfter,
        ) -> Result<()>
        where
            FBefore: FnOnce() -> FutBefore,
            FutBefore: std::future::Future<Output = ()>,
            FAfter: FnOnce() -> FutAfter,
            FutAfter: std::future::Future<Output = ()>,
        {
            let (pkg_path, release, expected_verified) = {
                let mut guard = self.inner.lock();
                ensure!(
                    guard.phase == DependencyTaskPhase::AwaitingInstallConfirm,
                    "No verified ProxyBridge installer package is ready to install"
                );
                let Some(path) = guard.downloaded_pkg_path.clone() else {
                    bail!("Downloaded ProxyBridge package path is missing");
                };
                let Some(rel) = guard.available_release.clone() else {
                    bail!("ProxyBridge release metadata is missing");
                };
                let Some(verified) = guard.verified_package.clone() else {
                    bail!("ProxyBridge verification metadata is missing");
                };
                ensure!(path.is_file(), "Downloaded ProxyBridge package no longer exists");
                if is_gui_running(None) {
                    bail!("ProxyBridge GUI is currently running. Quit ProxyBridge before installing or updating.");
                }
                guard.phase = DependencyTaskPhase::Installing;
                guard.error = None;
                (path, rel, verified)
            };

            // Re-verify right before invoking the elevated installer to prevent TOCTOU tampering.
            let verify_path = pkg_path.clone();
            let recheck = tokio::task::spawn_blocking(move || verify_downloaded_pkg(&verify_path, &release))
                .await
                .context("Failed to join pre-install verification task")?;
            match recheck {
                Ok(fresh) if fresh.sha256 == expected_verified.sha256 => {}
                Ok(_) => {
                    let _ = std::fs::remove_file(&pkg_path);
                    self.mark_failed("Downloaded package changed before installation; please download again".into());
                    bail!("Downloaded package changed before installation");
                }
                Err(error) => {
                    let _ = std::fs::remove_file(&pkg_path);
                    self.mark_failed(format!("Pre-install verification failed: {error:#}"));
                    return Err(error);
                }
            }

            before_install().await;

            let install_path = pkg_path.clone();
            let install_result = tokio::task::spawn_blocking(move || invoke_macos_installer(&install_path))
                .await
                .context("Failed to join macOS installer task")?;

            invalidate_signature_cache();
            let _ = std::fs::remove_file(&pkg_path);

            match install_result {
                Ok(()) => {
                    {
                        let mut guard = self.inner.lock();
                        guard.phase = DependencyTaskPhase::Idle;
                        guard.downloaded_pkg_path = None;
                        guard.verified_package = None;
                        guard.downloaded_bytes = 0;
                        guard.total_bytes = None;
                        guard.error = None;
                    }
                    after_install().await;
                    Ok(())
                }
                Err(InstallError::UserCancelled) => {
                    {
                        let mut guard = self.inner.lock();
                        guard.phase = DependencyTaskPhase::Cancelled;
                        guard.downloaded_pkg_path = None;
                        guard.verified_package = None;
                        guard.error = None;
                    }
                    after_install().await;
                    Ok(())
                }
                Err(InstallError::Failed(message)) => {
                    self.mark_failed(message.clone());
                    after_install().await;
                    bail!("{message}");
                }
            }
        }

        pub fn shutdown_cleanup(&self) {
            let (token, pkg_path) = {
                let mut guard = self.inner.lock();
                (guard.cancel_token.take(), guard.downloaded_pkg_path.take())
            };
            if let Some(token) = token {
                token.cancel();
            }
            if let Some(path) = pkg_path {
                let _ = std::fs::remove_file(path);
            }
            let _ = cleanup_stale_downloads();
        }

        fn mark_cancelled(&self) {
            let mut guard = self.inner.lock();
            if let Some(path) = guard.downloaded_pkg_path.take() {
                let _ = std::fs::remove_file(path);
            }
            guard.verified_package = None;
            guard.downloaded_bytes = 0;
            guard.total_bytes = None;
            guard.error = None;
            guard.phase = DependencyTaskPhase::Cancelled;
            guard.cancel_token = None;
        }

        fn mark_failed(&self, message: String) {
            let mut guard = self.inner.lock();
            if let Some(path) = guard.downloaded_pkg_path.take() {
                let _ = std::fs::remove_file(path);
            }
            guard.verified_package = None;
            guard.phase = DependencyTaskPhase::Failed;
            guard.error = Some(message);
            guard.cancel_token = None;
        }
    }

    pub fn invalidate_signature_cache() {
        *SIGNATURE_CACHE.lock() = None;
    }

    fn bundle_mtime(bundle_path: &Path) -> Option<SystemTime> {
        bundle_path
            .join("Contents/Info.plist")
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
    }

    pub fn verify_installed_app_signature(bundle_path: &Path, force: bool) -> SignatureCheckResult {
        let mtime = bundle_mtime(bundle_path);
        if !force
            && let Some(cached) = SIGNATURE_CACHE.lock().as_ref()
            && cached.mtime == mtime
        {
            return cached.result.clone();
        }

        let result = run_codesign_verification(bundle_path);
        *SIGNATURE_CACHE.lock() = Some(CachedSignature {
            mtime,
            result: result.clone(),
        });
        result
    }

    fn run_codesign_verification(bundle_path: &Path) -> SignatureCheckResult {
        let verify_output = match std::process::Command::new("/usr/bin/codesign")
            .args(["--verify", "--deep", "--strict"])
            .arg(bundle_path)
            .output()
        {
            Ok(output) => output,
            Err(error) => {
                return SignatureCheckResult {
                    valid: false,
                    team_id: None,
                    authority: None,
                    error: Some(format!("Failed to execute codesign verification: {error}")),
                };
            }
        };

        if !verify_output.status.success() {
            let stderr = String::from_utf8_lossy(&verify_output.stderr).trim().to_owned();
            return SignatureCheckResult {
                valid: false,
                team_id: None,
                authority: None,
                error: Some(if stderr.is_empty() {
                    "ProxyBridge.app failed macOS codesign integrity verification".into()
                } else {
                    format!("ProxyBridge.app signature verification failed: {stderr}")
                }),
            };
        }

        let details_output = match std::process::Command::new("/usr/bin/codesign")
            .args(["-dv", "--verbose=4"])
            .arg(bundle_path)
            .output()
        {
            Ok(output) => output,
            Err(error) => {
                return SignatureCheckResult {
                    valid: false,
                    team_id: None,
                    authority: None,
                    error: Some(format!("Failed to inspect ProxyBridge.app signature: {error}")),
                };
            }
        };

        if !details_output.status.success() {
            return SignatureCheckResult {
                valid: false,
                team_id: None,
                authority: None,
                error: Some("Unable to read ProxyBridge.app signing identity".into()),
            };
        }

        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&details_output.stdout),
            String::from_utf8_lossy(&details_output.stderr)
        );
        parse_codesign_details(&combined)
    }

    pub fn detect_system_extension_status() -> (ExtensionAuthStatus, Option<String>) {
        let Ok(output) = std::process::Command::new("/usr/bin/systemextensionsctl")
            .arg("list")
            .output()
        else {
            return (ExtensionAuthStatus::Unknown, None);
        };
        if !output.status.success() {
            return (ExtensionAuthStatus::Unknown, None);
        }
        let text = String::from_utf8_lossy(&output.stdout);
        parse_systemextensionsctl_output(&text)
    }

    pub fn open_extension_settings() -> Result<()> {
        let major_version = std::process::Command::new("/usr/bin/sw_vers")
            .arg("-productVersion")
            .output()
            .ok()
            .and_then(|out| {
                let text = String::from_utf8_lossy(&out.stdout);
                text.trim().split('.').next()?.parse::<u64>().ok()
            })
            .unwrap_or(14);

        let candidates: &[&str] = if major_version >= 15 {
            &[
                "x-apple.systempreferences:com.apple.LoginItems-Settings.extension",
                "x-apple.systempreferences:com.apple.settings.PrivacySecurity.extension",
            ]
        } else {
            &[
                "x-apple.systempreferences:com.apple.settings.PrivacySecurity.extension",
                "x-apple.systempreferences:com.apple.preference.security?Privacy",
            ]
        };

        for target in candidates {
            if let Ok(status) = std::process::Command::new("/usr/bin/open").arg(target).status()
                && status.success()
            {
                return Ok(());
            }
        }
        bail!("Failed to open macOS System Settings for Network Extension authorization")
    }

    fn download_dir() -> Result<PathBuf> {
        let dir = dirs::app_home_dir()?.join(DOWNLOAD_DIR_NAME);
        std::fs::create_dir_all(&dir).with_context(|| format!("Failed to create {}", dir.display()))?;
        Ok(dir)
    }

    fn cleanup_stale_downloads() -> Result<()> {
        let dir = dirs::app_home_dir()?.join(DOWNLOAD_DIR_NAME);
        if !dir.is_dir() {
            return Ok(());
        }
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
        Ok(())
    }

    fn build_static_webpki_tls_config() -> Result<rustls::ClientConfig> {
        let root_store = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let mut config =
            rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
                .with_safe_default_protocol_versions()?
                .with_root_certificates(root_store)
                .with_no_client_auth();
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        Ok(config)
    }

    fn build_http_client(proxy_url: Option<&str>, timeout_secs: u64, static_roots: bool) -> Result<Client> {
        let mut headers = HeaderMap::new();
        headers.insert(
            USER_AGENT,
            HeaderValue::from_str(&format!("clash-verge/v{}", env!("CARGO_PKG_VERSION")))?,
        );
        headers.insert(ACCEPT, HeaderValue::from_static("application/vnd.github+json"));

        let mut builder = Client::builder()
            .tls_backend_rustls()
            .redirect(reqwest::redirect::Policy::limited(10))
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(timeout_secs))
            .default_headers(headers);

        if static_roots {
            builder = builder.tls_backend_preconfigured(build_static_webpki_tls_config()?);
        }

        if let Some(proxy_str) = proxy_url {
            builder = builder.proxy(Proxy::all(proxy_str)?);
        } else {
            builder = builder.no_proxy();
        }

        Ok(builder.build()?)
    }

    async fn resolve_mihomo_proxy_url() -> Option<String> {
        let runtime_arc = Config::runtime().await.data_arc();
        let runtime_config = runtime_arc.config.as_ref().cloned();
        drop(runtime_arc);

        let port = MixedPort::desired().await;
        if port == 0 {
            return None;
        }
        if let Some(endpoint) = extract_main_endpoint(runtime_config.as_ref())
            && !endpoint.user.is_empty()
        {
            let user = percent_encoding::utf8_percent_encode(&endpoint.user, percent_encoding::NON_ALPHANUMERIC);
            let pass = percent_encoding::utf8_percent_encode(&endpoint.password, percent_encoding::NON_ALPHANUMERIC);
            return Some(format!("http://{user}:{pass}@127.0.0.1:{port}"));
        }
        Some(format!("http://127.0.0.1:{port}"))
    }

    async fn send_with_proxy_and_direct_fallback(url: &str, timeout_secs: u64) -> Result<(reqwest::Response, bool)> {
        let proxy_url = resolve_mihomo_proxy_url().await;
        let mut attempts: Vec<(Option<String>, bool)> = Vec::with_capacity(4);
        if let Some(proxy) = proxy_url {
            attempts.push((Some(proxy.clone()), false));
            attempts.push((Some(proxy), true));
        }
        attempts.push((None, false));
        attempts.push((None, true));

        let mut last_error: Option<anyhow::Error> = None;
        for (proxy, static_roots) in attempts {
            let used_proxy = proxy.is_some();
            let client = match build_http_client(proxy.as_deref(), timeout_secs, static_roots) {
                Ok(client) => client,
                Err(error) => {
                    last_error = Some(error);
                    continue;
                }
            };
            match client.get(url).send().await {
                Ok(response) if response.status().is_success() => return Ok((response, used_proxy)),
                Ok(response) => {
                    let status = response.status();
                    last_error = Some(anyhow!("GitHub request failed with HTTP {status}"));
                    if status.is_client_error() && !used_proxy {
                        break;
                    }
                }
                Err(error) => {
                    logging!(
                        debug,
                        Type::Core,
                        "ProxyBridge fetch attempt (proxy={used_proxy}, static_roots={static_roots}) failed: {error}"
                    );
                    last_error = Some(anyhow::Error::new(error));
                }
            }
        }

        Err(last_error.unwrap_or_else(|| anyhow!("Failed to reach GitHub")))
    }

    async fn fetch_compatible_release(requested_version: Option<&str>) -> Result<(super::ReleaseSelection, bool)> {
        let (response, used_proxy) = send_with_proxy_and_direct_fallback(PROXYBRIDGE_RELEASES_API_URL, 25).await?;
        let releases: Vec<GitHubRelease> = response
            .json()
            .await
            .context("Failed to parse ProxyBridge GitHub Releases response")?;
        let selection = select_compatible_release(&releases, std::env::consts::ARCH, requested_version);
        Ok((selection, used_proxy))
    }

    async fn download_release_pkg<FProgress>(
        release: &CompatibleReleaseInfo,
        cancel: &CancellationToken,
        mut on_progress: FProgress,
    ) -> Result<PathBuf>
    where
        FProgress: FnMut(u64, Option<u64>, bool),
    {
        let dir = download_dir()?;
        let safe_name = Path::new(&release.asset_name)
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty() && name.ends_with(".pkg"))
            .context("Invalid ProxyBridge installer asset filename")?;
        let final_path = dir.join(safe_name);
        let part_path = dir.join(format!("{safe_name}.part"));
        let _ = tokio::fs::remove_file(&part_path).await;
        let _ = tokio::fs::remove_file(&final_path).await;

        let (mut response, used_proxy) = tokio::select! {
            () = cancel.cancelled() => bail!("Download cancelled"),
            result = send_with_proxy_and_direct_fallback(&release.download_url, 300) => result?,
        };

        let total_bytes = response.content_length().or(release.size_bytes);
        if let Some(total) = total_bytes {
            ensure!(total <= MAX_PKG_BYTES, "Installer package exceeds maximum allowed size");
        }

        let mut file = tokio::fs::File::create(&part_path)
            .await
            .with_context(|| format!("Failed to create {}", part_path.display()))?;
        let mut downloaded: u64 = 0;
        on_progress(0, total_bytes, used_proxy);

        loop {
            let chunk = tokio::select! {
                () = cancel.cancelled() => {
                    drop(file);
                    let _ = tokio::fs::remove_file(&part_path).await;
                    bail!("Download cancelled");
                }
                next = response.chunk() => next.context("Failed while reading installer download stream")?,
            };
            let Some(bytes) = chunk else {
                break;
            };
            downloaded = downloaded.saturating_add(bytes.len() as u64);
            if downloaded > MAX_PKG_BYTES {
                drop(file);
                let _ = tokio::fs::remove_file(&part_path).await;
                bail!("Installer download exceeded maximum allowed size");
            }
            if let Err(error) = file.write_all(&bytes).await {
                drop(file);
                let _ = tokio::fs::remove_file(&part_path).await;
                return Err(error).context("Failed to write downloaded installer chunk");
            }
            on_progress(downloaded, total_bytes, used_proxy);
        }

        file.flush()
            .await
            .context("Failed to flush downloaded installer file")?;
        drop(file);

        tokio::fs::rename(&part_path, &final_path)
            .await
            .context("Failed to finalize downloaded installer file")?;
        Ok(final_path)
    }

    fn verify_downloaded_pkg(pkg_path: &Path, release: &CompatibleReleaseInfo) -> Result<VerifiedPackageInfo> {
        let bytes = std::fs::read(pkg_path).with_context(|| format!("Failed to read {}", pkg_path.display()))?;
        let digest = Sha256::digest(&bytes);
        let mut sha256 = String::with_capacity(digest.len() * 2);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut sha256, "{byte:02x}");
        }

        if let Some(expected) = release.sha256.as_deref() {
            ensure!(
                sha256.eq_ignore_ascii_case(expected),
                "SHA-256 checksum mismatch (expected {expected}, got {sha256})"
            );
        }

        let pkgutil = std::process::Command::new("/usr/sbin/pkgutil")
            .args(["--check-signature"])
            .arg(pkg_path)
            .output()
            .context("Failed to execute /usr/sbin/pkgutil --check-signature")?;
        let pkgutil_text = format!(
            "{}\n{}",
            String::from_utf8_lossy(&pkgutil.stdout),
            String::from_utf8_lossy(&pkgutil.stderr)
        );
        ensure!(
            pkgutil.status.success(),
            "Package signature check failed: {}",
            pkgutil_text.trim()
        );
        let sig_info = parse_pkgutil_signature(&pkgutil_text)?;

        let spctl = std::process::Command::new("/usr/sbin/spctl")
            .args(["--assess", "--type", "install", "--verbose=4"])
            .arg(pkg_path)
            .output()
            .context("Failed to execute /usr/sbin/spctl --assess")?;
        let spctl_text = format!(
            "{}\n{}",
            String::from_utf8_lossy(&spctl.stdout),
            String::from_utf8_lossy(&spctl.stderr)
        );
        ensure!(
            spctl.status.success(),
            "Package notarization / Gatekeeper check failed: {}",
            spctl_text.trim()
        );
        parse_spctl_install_assessment(&spctl_text)?;

        Ok(VerifiedPackageInfo {
            version: release.version.clone(),
            asset_name: release.asset_name.clone(),
            sha256,
            expected_sha256: release.sha256.clone(),
            signer_authority: sig_info.authority,
            team_id: sig_info.team_id,
            notarized: true,
        })
    }

    enum InstallError {
        UserCancelled,
        Failed(String),
    }

    fn invoke_macos_installer(pkg_path: &Path) -> std::result::Result<(), InstallError> {
        let pkg_str = pkg_path
            .to_str()
            .ok_or_else(|| InstallError::Failed("Installer path contains invalid UTF-8".into()))?;
        let shell_cmd = format!("/usr/sbin/installer -pkg {} -target /", shell_single_quote(pkg_str));
        let prompt = "Clash Verge Rev wants to install the verified official ProxyBridge package.";
        let script = format!(
            r#"do shell script "{}" with administrator privileges with prompt "{}""#,
            escape_osascript_string(&shell_cmd),
            escape_osascript_string(prompt)
        );

        let output = std::process::Command::new("/usr/bin/osascript")
            .args(["-e", &script])
            .output()
            .map_err(|error| InstallError::Failed(format!("Failed to launch macOS installer: {error}")))?;

        if output.status.success() {
            // Confirm the bundle is present and validly signed after installation.
            let sig = verify_installed_app_signature(Path::new(DEFAULT_APP_BUNDLE), true);
            if !sig.valid {
                return Err(InstallError::Failed(sig.error.unwrap_or_else(|| {
                    "Installed ProxyBridge.app failed post-install signature verification".into()
                })));
            }
            return Ok(());
        }

        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let lower = stderr.to_ascii_lowercase();
        if lower.contains("(-128)") || lower.contains("user canceled") || lower.contains("user cancelled") {
            return Err(InstallError::UserCancelled);
        }
        Err(InstallError::Failed(if stderr.is_empty() {
            format!("macOS installer failed with status {}", output.status)
        } else {
            format!("macOS installer failed: {stderr}")
        }))
    }
}

#[cfg(all(target_os = "macos", feature = "proxybridge-macos"))]
pub use macos_runtime::{
    DependencyManager, detect_system_extension_status, invalidate_signature_cache, open_extension_settings,
    verify_installed_app_signature,
};

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::{
        GitHubAsset, GitHubRelease, SemVer, classify_cli_output_line, compute_health_status, extract_sha256_digest,
        is_compatible_version, is_newer_compatible_version, merge_extension_status, parse_codesign_details,
        parse_pkgutil_signature, parse_semver, parse_spctl_install_assessment, parse_systemextensionsctl_output,
        select_compatible_release,
    };
    use crate::application_proxy::model::{CliLifecyclePhase, DependencyHealthStatus, ExtensionAuthStatus};

    #[test]
    fn semver_parsing_and_compatibility_enforce_4_1_to_4_x() {
        assert_eq!(parse_semver("4.1.0"), Some(SemVer::new(4, 1, 0)));
        assert_eq!(parse_semver("v4.3.0_Macos"), Some(SemVer::new(4, 3, 0)));
        assert_eq!(parse_semver("v4.1.2_MacOS"), Some(SemVer::new(4, 1, 2)));
        assert_eq!(parse_semver("v3.0"), Some(SemVer::new(3, 0, 0)));
        assert_eq!(parse_semver("v4.2.0-beta.1"), None);

        assert!(!is_compatible_version(SemVer::new(4, 0, 0)));
        assert!(is_compatible_version(SemVer::new(4, 1, 0)));
        assert!(is_compatible_version(SemVer::new(4, 3, 0)));
        assert!(!is_compatible_version(SemVer::new(5, 0, 0)));

        assert!(is_newer_compatible_version(Some("4.1.0"), "4.3.0"));
        assert!(!is_newer_compatible_version(Some("4.3.0"), "4.3.0"));
        assert!(!is_newer_compatible_version(Some("4.3.0"), "5.0.0"));
    }

    #[test]
    fn release_selection_skips_windows_linux_and_incompatible_major() {
        let releases = vec![
            GitHubRelease {
                tag_name: "v5.0.0_Macos".into(),
                html_url: "https://github.com/InterceptSuite/ProxyBridge/releases/tag/v5.0.0_Macos".into(),
                draft: false,
                prerelease: false,
                published_at: None,
                body: None,
                assets: vec![GitHubAsset {
                    name: "ProxyBridge-v5.0.0-Universal-Installer.pkg".into(),
                    browser_download_url: "https://github.com/InterceptSuite/ProxyBridge/releases/download/v5.0.0_Macos/ProxyBridge-v5.0.0-Universal-Installer.pkg".into(),
                    size: Some(3_100_000),
                    digest: None,
                }],
            },
            GitHubRelease {
                tag_name: "v4.4.0_Windows".into(),
                html_url: "https://github.com/InterceptSuite/ProxyBridge/releases/tag/v4.4.0_Windows".into(),
                draft: false,
                prerelease: false,
                published_at: Some("2026-12-05T07:40:28Z".into()),
                body: None,
                assets: vec![GitHubAsset {
                    name: "ProxyBridge-Setup-4.4.0.exe".into(),
                    browser_download_url: "https://github.com/InterceptSuite/ProxyBridge/releases/download/v4.4.0_Windows/ProxyBridge-Setup-4.4.0.exe".into(),
                    size: Some(822_000),
                    digest: Some("sha256:9215b580de4e98e8d28c88273137aa642cda05a23eab5ff9fa7c3cf500d24a5a".into()),
                }],
            },
            GitHubRelease {
                tag_name: "v4.3.0_Macos".into(),
                html_url: "https://github.com/InterceptSuite/ProxyBridge/releases/tag/v4.3.0_Macos".into(),
                draft: false,
                prerelease: false,
                published_at: Some("2026-12-05T14:24:00Z".into()),
                body: None,
                assets: vec![GitHubAsset {
                    name: "ProxyBridge-v4.3.0-Universal-Installer.pkg".into(),
                    browser_download_url: "https://github.com/InterceptSuite/ProxyBridge/releases/download/v4.3.0_Macos/ProxyBridge-v4.3.0-Universal-Installer.pkg".into(),
                    size: Some(3_001_263),
                    digest: Some("sha256:acc5c06c8a06ebe8d7ef99d3472bc0dbc2e15e7651c7a1191de81af668e457d2".into()),
                }],
            },
            GitHubRelease {
                tag_name: "v4.2.0_Macos".into(),
                html_url: "https://github.com/InterceptSuite/ProxyBridge/releases/tag/v4.2.0_Macos".into(),
                draft: false,
                prerelease: false,
                published_at: Some("2026-12-04T17:40:25Z".into()),
                body: None,
                assets: vec![GitHubAsset {
                    name: "ProxyBridge-v4.2.0-Universal-Installer.pkg".into(),
                    browser_download_url: "https://github.com/InterceptSuite/ProxyBridge/releases/download/v4.2.0_Macos/ProxyBridge-v4.2.0-Universal-Installer.pkg".into(),
                    size: Some(2_916_812),
                    digest: Some("sha256:969a6b0b6baf957a977c9e7226f7a1136555597604727d63ca3a9949e831b11c".into()),
                }],
            },
            GitHubRelease {
                tag_name: "v4.0.0".into(),
                html_url: "https://github.com/InterceptSuite/ProxyBridge/releases/tag/v4.0.0".into(),
                draft: false,
                prerelease: false,
                published_at: None,
                body: None,
                assets: vec![GitHubAsset {
                    name: "ProxyBridge-v4.0.0-Universal-Installer.pkg".into(),
                    browser_download_url: "https://github.com/InterceptSuite/ProxyBridge/releases/download/v4.0.0/ProxyBridge-v4.0.0-Universal-Installer.pkg".into(),
                    size: Some(2_200_000),
                    digest: None,
                }],
            },
        ];

        for arch in ["aarch64", "arm64", "x86_64", "x64"] {
            let selected = select_compatible_release(&releases, arch, None);
            let compatible = selected.compatible.expect("should select v4.3.0_Macos");
            assert_eq!(compatible.version, "4.3.0");
            assert_eq!(compatible.tag, "v4.3.0_Macos");
            assert_eq!(compatible.asset_name, "ProxyBridge-v4.3.0-Universal-Installer.pkg");
            assert_eq!(compatible.size_bytes, Some(3_001_263));
            assert_eq!(
                compatible.sha256.as_deref(),
                Some("acc5c06c8a06ebe8d7ef99d3472bc0dbc2e15e7651c7a1191de81af668e457d2")
            );
            assert_eq!(selected.latest_incompatible_version.as_deref(), Some("5.0.0"));

            // Requesting the Windows-only 4.4.0 version must not select v4.4.0_Windows.
            let windows_only = select_compatible_release(&releases, arch, Some("4.4.0"));
            assert!(windows_only.compatible.is_none());
        }
    }

    #[test]
    fn signature_and_notarization_parsers_validate_official_identity() {
        let valid_codesign = "\
Executable=/Applications/ProxyBridge.app/Contents/MacOS/ProxyBridge
Identifier=com.interceptsuite.ProxyBridge
TeamIdentifier=L4HJT32Z59
Authority=Developer ID Application: Sourav Kalal (L4HJT32Z59)
Authority=Developer ID Certification Authority
Authority=Apple Root CA
";
        let res = parse_codesign_details(valid_codesign);
        assert!(res.valid);
        assert_eq!(res.team_id.as_deref(), Some("L4HJT32Z59"));

        let wrong_team = valid_codesign.replace("L4HJT32Z59", "FAKE123456");
        assert!(!parse_codesign_details(&wrong_team).valid);

        let valid_pkgutil = "\
Package \"ProxyBridge-v4.3.0-Universal-Installer.pkg\":
   Status: signed by a developer certificate issued by Apple for distribution
   Notarization: trusted by the Apple notary service
   Certificate Chain:
    1. Developer ID Installer: Sourav Kalal (L4HJT32Z59)
    2. Developer ID Certification Authority
    3. Apple Root CA
";
        let pkg_info = parse_pkgutil_signature(valid_pkgutil).expect("valid official pkg");
        assert_eq!(pkg_info.team_id, "L4HJT32Z59");
        assert!(parse_pkgutil_signature(&valid_pkgutil.replace("L4HJT32Z59", "OTHER99999")).is_err());

        assert!(parse_spctl_install_assessment("pb.pkg: accepted\nsource=Notarized Developer ID\n").is_ok());
        assert!(parse_spctl_install_assessment("pb.pkg: rejected\n").is_err());
        assert_eq!(
            extract_sha256_digest(Some(
                "sha256:ACC5C06C8A06EBE8D7EF99D3472BC0DBC2E15E7651C7A1191DE81AF668E457D2"
            ))
            .as_deref(),
            Some("acc5c06c8a06ebe8d7ef99d3472bc0dbc2e15e7651c7a1191de81af668e457d2")
        );
    }

    #[test]
    fn extension_and_cli_phase_parsers_distinguish_approval_from_active() {
        let enabled = "\
1 extension(s)
--- com.apple.system_extension.network_extension
enabled\tactive\tteamID\tbundleID (version)\tname\t[state]
*\t*\tL4HJT32Z59\tcom.interceptsuite.ProxyBridge.extension (4.3.0/1)\tProxyBridge Extension\t[activated enabled]
";
        assert_eq!(
            parse_systemextensionsctl_output(enabled).0,
            ExtensionAuthStatus::Authorized
        );

        let waiting = enabled.replace("[activated enabled]", "[activated waiting for user]");
        assert_eq!(
            parse_systemextensionsctl_output(&waiting).0,
            ExtensionAuthStatus::WaitingForApproval
        );

        assert_eq!(
            classify_cli_output_line("Extension: waiting for your approval. Open System Settings > Privacy & Security"),
            Some(CliLifecyclePhase::WaitingExtensionApproval)
        );
        assert_eq!(
            classify_cli_output_line(
                "Network configuration: setting up (macOS asks you to allow it the first time)..."
            ),
            Some(CliLifecyclePhase::WaitingNetworkPermission)
        );
        assert_eq!(
            classify_cli_output_line("Redirecting traffic. Press Ctrl+C to stop."),
            Some(CliLifecyclePhase::Active)
        );

        assert_eq!(
            merge_extension_status(ExtensionAuthStatus::NotApproved, CliLifecyclePhase::Starting),
            ExtensionAuthStatus::NotApproved
        );
        assert_eq!(
            compute_health_status(
                true,
                true,
                true,
                ExtensionAuthStatus::NotApproved,
                CliLifecyclePhase::WaitingExtensionApproval,
                false,
                false,
            ),
            DependencyHealthStatus::ExtensionNeedsApproval
        );
        assert_eq!(
            compute_health_status(
                true,
                true,
                true,
                ExtensionAuthStatus::Authorized,
                CliLifecyclePhase::Active,
                false,
                false,
            ),
            DependencyHealthStatus::Ready
        );
    }
}
