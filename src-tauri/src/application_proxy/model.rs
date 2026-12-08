use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub const PROXYBRIDGE_PROJECT_URL: &str = "https://github.com/InterceptSuite/ProxyBridge";
pub const PROXYBRIDGE_DOWNLOAD_URL: &str = "https://github.com/InterceptSuite/ProxyBridge/releases";
pub const PROXYBRIDGE_LICENSE_NOTICE: &str = "MIT License — Copyright (c) 2025 Anof-cyber/InterceptSuite";
pub const PROXYBRIDGE_MIN_COMPATIBLE_VERSION: &str = "4.1.0";
pub const PROXYBRIDGE_MAX_COMPATIBLE_MAJOR: u64 = 4;
pub const PROXYBRIDGE_BUNDLE_ID: &str = "com.interceptsuite.ProxyBridge";
pub const PROXYBRIDGE_EXTENSION_ID: &str = "com.interceptsuite.ProxyBridge.extension";
pub const PROXYBRIDGE_TEAM_ID: &str = "L4HJT32Z59";
pub const MAX_RULES: usize = 500;
pub const MAX_RULE_SETS: usize = 100;
pub const MAX_RULES_PER_SET: usize = 5000;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    #[default]
    Proxy,
    Direct,
    Block,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    #[default]
    Both,
    Tcp,
    Udp,
}

impl Protocol {
    pub const fn as_proxybridge(self) -> &'static str {
        match self {
            Self::Both => "BOTH",
            Self::Tcp => "TCP",
            Self::Udp => "UDP",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum RouteMode {
    /// Forward to Clash Verge's main Mihomo instance (follows main mode & selections).
    #[default]
    Default,
    /// Forward to the dedicated secondary Mihomo instance in Rule mode (unaffected by main mode).
    Rule,
    /// Forward to a dedicated secondary listener pinned to a specific node or proxy group.
    GlobalNode,
    /// Forward to a dedicated secondary listener running a custom Mihomo sub-rules set.
    RuleSet,
}

const fn default_true() -> bool {
    true
}

fn default_wildcard() -> String {
    "*".into()
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomRuleSet {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub rules: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Rule {
    pub id: u32,
    pub name: String,
    /// macOS bundle identifier (e.g. `com.google.Chrome`), process name, or wildcard (`*chrome*`).
    pub pattern: String,
    #[serde(default = "default_wildcard")]
    pub target_hosts: String,
    #[serde(default = "default_wildcard")]
    pub target_ports: String,
    #[serde(default)]
    pub protocol: Protocol,
    #[serde(default)]
    pub action: Action,
    #[serde(default)]
    pub route_mode: RouteMode,
    #[serde(default)]
    pub route_target: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub send_domain_to_proxy: bool,
    pub rules: Vec<Rule>,
    pub rule_sets: Vec<CustomRuleSet>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            send_domain_to_proxy: true,
            rules: Vec::new(),
            rule_sets: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Stored {
    pub settings: Settings,
    pub last_id: u32,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DependencyHealthStatus {
    #[default]
    NotInstalled,
    Ready,
    IncompatibleVersion,
    InvalidSignature,
    ExtensionNeedsApproval,
    RuntimeError,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ExtensionAuthStatus {
    #[default]
    Unknown,
    NotApproved,
    WaitingForApproval,
    WaitingNetworkPermission,
    Authorized,
    NeedsReboot,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum CliLifecyclePhase {
    #[default]
    Stopped,
    Starting,
    WaitingExtensionApproval,
    WaitingNetworkPermission,
    Active,
    NeedsReboot,
    Error,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DependencyTaskPhase {
    #[default]
    Idle,
    Checking,
    Downloading,
    Verifying,
    AwaitingInstallConfirm,
    Installing,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompatibleReleaseInfo {
    pub version: String,
    pub tag: String,
    pub asset_name: String,
    pub download_url: String,
    pub release_url: String,
    pub size_bytes: Option<u64>,
    pub sha256: Option<String>,
    pub published_at: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifiedPackageInfo {
    pub version: String,
    pub asset_name: String,
    pub sha256: String,
    pub expected_sha256: Option<String>,
    pub signer_authority: String,
    pub team_id: String,
    pub notarized: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DependencySnapshot {
    pub phase: DependencyTaskPhase,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub progress_percent: Option<u8>,
    pub used_proxy: Option<bool>,
    pub available_release: Option<CompatibleReleaseInfo>,
    pub verified_package: Option<VerifiedPackageInfo>,
    pub update_available: bool,
    pub latest_incompatible_version: Option<String>,
    pub last_checked_at: Option<String>,
    pub error: Option<String>,
    pub project_url: String,
    pub license_notice: String,
}

impl Default for DependencySnapshot {
    fn default() -> Self {
        Self {
            phase: DependencyTaskPhase::Idle,
            downloaded_bytes: 0,
            total_bytes: None,
            progress_percent: None,
            used_proxy: None,
            available_release: None,
            verified_package: None,
            update_available: false,
            latest_incompatible_version: None,
            last_checked_at: None,
            error: None,
            project_url: PROXYBRIDGE_PROJECT_URL.into(),
            license_notice: PROXYBRIDGE_LICENSE_NOTICE.into(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyBridgeInstallStatus {
    pub installed: bool,
    pub binary_path: Option<String>,
    pub version: Option<String>,
    pub gui_running: bool,
    pub download_url: String,
    pub status: DependencyHealthStatus,
    pub compatible: bool,
    pub min_compatible_version: String,
    pub max_compatible_major: u64,
    pub signature_valid: bool,
    pub signature_team_id: Option<String>,
    pub signature_authority: Option<String>,
    pub signature_error: Option<String>,
    pub extension_status: ExtensionAuthStatus,
    pub extension_detail: Option<String>,
    pub cli_phase: CliLifecyclePhase,
}

impl Default for ProxyBridgeInstallStatus {
    fn default() -> Self {
        Self {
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
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutingOptions {
    pub groups: Vec<String>,
    pub nodes: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub running: bool,
    pub proxybridge: ProxyBridgeInstallStatus,
    pub dependency: DependencySnapshot,
    pub tun_conflict: bool,
    pub system_proxy: bool,
    pub endpoint_ready: bool,
    pub secondary_core_running: bool,
    pub secondary_core_listeners: usize,
    pub error: Option<String>,
    pub recent_logs: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct View {
    pub settings: Settings,
    pub stats: Snapshot,
    pub routing_options: RoutingOptions,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstalledApp {
    pub name: String,
    pub bundle_id: String,
    pub path: String,
}

fn normalize_hosts(value: &str) -> Result<String> {
    let trimmed = value.trim();
    ensure!(
        trimmed.len() < 65536 && !trimmed.contains('\0'),
        "Invalid target hosts filter"
    );
    if trimmed.is_empty() || trimmed == "*" {
        return Ok("*".into());
    }
    let normalized = trimmed
        .split([',', ';', '\n'])
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .collect::<Vec<_>>()
        .join(";");
    Ok(if normalized.is_empty() { "*".into() } else { normalized })
}

fn normalize_ports(value: &str) -> Result<String> {
    let trimmed = value.trim();
    ensure!(
        trimmed.len() < 65536 && !trimmed.contains('\0'),
        "Invalid target ports filter"
    );
    if trimmed.is_empty() || trimmed == "*" {
        return Ok("*".into());
    }
    let normalized = trimmed
        .split([',', ';', '\n'])
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .collect::<Vec<_>>()
        .join(",");
    Ok(if normalized.is_empty() { "*".into() } else { normalized })
}

fn sanitize_rule_set_id(raw: &str) -> String {
    raw.trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .collect()
}

pub fn validate_settings(settings: &mut Settings, last_id: &mut u32) -> Result<()> {
    let mut rule_set_ids = BTreeSet::new();
    let mut cleaned_sets = Vec::with_capacity(settings.rule_sets.len());
    ensure!(
        settings.rule_sets.len() <= MAX_RULE_SETS,
        "A maximum of {MAX_RULE_SETS} custom rule sets is supported"
    );

    for (index, mut set) in std::mem::take(&mut settings.rule_sets).into_iter().enumerate() {
        set.name = set.name.trim().to_owned();
        ensure!(
            !set.name.is_empty() && set.name.len() <= 128,
            "Invalid custom rule set name"
        );
        let mut id = sanitize_rule_set_id(&set.id);
        if id.is_empty() {
            id = format!("set_{}", index + 1);
        }
        ensure!(
            id.len() <= 64 && rule_set_ids.insert(id.clone()),
            "Duplicate or invalid custom rule set ID: {id}"
        );
        set.id = id;
        let rules: Vec<String> = set
            .rules
            .into_iter()
            .map(|line| line.trim().to_owned())
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .collect();
        ensure!(
            rules.len() <= MAX_RULES_PER_SET,
            "Custom rule set \"{}\" exceeds {MAX_RULES_PER_SET} rules",
            set.name
        );
        set.rules = rules;
        cleaned_sets.push(set);
    }
    settings.rule_sets = cleaned_sets;

    let mut ids = BTreeSet::new();
    let mut seen_keys = BTreeSet::new();
    let mut unique = Vec::with_capacity(settings.rules.len());

    for mut rule in std::mem::take(&mut settings.rules) {
        rule.pattern = rule.pattern.trim().to_owned();
        ensure!(
            !rule.pattern.is_empty() && rule.pattern.len() < 4096 && !rule.pattern.contains('\0'),
            "Invalid application bundle ID or process pattern"
        );
        rule.name = rule.name.trim().to_owned();
        ensure!(
            !rule.name.is_empty() && rule.name.len() <= 256,
            "Invalid application display name"
        );
        rule.target_hosts = normalize_hosts(&rule.target_hosts)?;
        rule.target_ports = normalize_ports(&rule.target_ports)?;
        rule.route_target = rule.route_target.trim().to_owned();

        if rule.action != Action::Proxy {
            rule.route_mode = RouteMode::Default;
            rule.route_target.clear();
        } else {
            match rule.route_mode {
                RouteMode::Default | RouteMode::Rule => {
                    rule.route_target.clear();
                }
                RouteMode::GlobalNode => {
                    ensure!(
                        !rule.enabled || !rule.route_target.is_empty(),
                        "Application \"{}\" requires a proxy node or group",
                        rule.name
                    );
                }
                RouteMode::RuleSet => {
                    ensure!(
                        !rule.enabled || rule_set_ids.contains(&rule.route_target),
                        "Application \"{}\" references a missing custom rule set",
                        rule.name
                    );
                }
            }
        }

        let dedup_key = (
            rule.pattern.to_lowercase(),
            rule.target_hosts.to_lowercase(),
            rule.target_ports.to_lowercase(),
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

    ensure!(
        unique.len() <= MAX_RULES,
        "A maximum of {MAX_RULES} application rules is supported"
    );
    settings.rules = unique;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::{Action, CustomRuleSet, Protocol, RouteMode, Rule, Settings, validate_settings};

    #[test]
    fn validate_normalizes_filters_and_deduplicates() {
        let mut settings = Settings {
            enabled: true,
            send_domain_to_proxy: true,
            rule_sets: vec![CustomRuleSet {
                id: "work".into(),
                name: "Work Rules".into(),
                rules: vec![
                    "  # comment".into(),
                    " DOMAIN-SUFFIX,corp.example,DIRECT ".into(),
                    "".into(),
                    "MATCH,Proxy".into(),
                ],
            }],
            rules: vec![
                Rule {
                    id: 0,
                    name: "Chrome".into(),
                    pattern: " com.google.Chrome ".into(),
                    target_hosts: "google.com, *.github.com".into(),
                    target_ports: "80; 443".into(),
                    protocol: Protocol::Tcp,
                    action: Action::Proxy,
                    route_mode: RouteMode::RuleSet,
                    route_target: "work".into(),
                    enabled: true,
                },
                Rule {
                    id: 0,
                    name: "Chrome duplicate".into(),
                    pattern: "COM.GOOGLE.CHROME".into(),
                    target_hosts: "google.com;*.github.com".into(),
                    target_ports: "80,443".into(),
                    protocol: Protocol::Tcp,
                    action: Action::Direct,
                    route_mode: RouteMode::Default,
                    route_target: String::new(),
                    enabled: true,
                },
            ],
        };
        let mut last_id = 0;
        validate_settings(&mut settings, &mut last_id).expect("settings should validate");
        assert_eq!(
            settings.rule_sets[0].rules,
            vec!["DOMAIN-SUFFIX,corp.example,DIRECT", "MATCH,Proxy"]
        );
        assert_eq!(settings.rules.len(), 1);
        assert_eq!(settings.rules[0].id, 1);
        assert_eq!(settings.rules[0].target_hosts, "google.com;*.github.com");
        assert_eq!(settings.rules[0].target_ports, "80,443");
        assert_eq!(last_id, 1);
    }

    #[test]
    fn validate_rejects_enabled_global_node_without_target() {
        let mut settings = Settings {
            enabled: true,
            rules: vec![Rule {
                id: 1,
                name: "Slack".into(),
                pattern: "com.tinyspeck.slackmacgap".into(),
                target_hosts: "*".into(),
                target_ports: "*".into(),
                protocol: Protocol::Both,
                action: Action::Proxy,
                route_mode: RouteMode::GlobalNode,
                route_target: "   ".into(),
                enabled: true,
            }],
            ..Settings::default()
        };
        let mut last_id = 1;
        assert!(validate_settings(&mut settings, &mut last_id).is_err());
    }
}
