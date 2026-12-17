use super::model::{Action, CustomRuleSet, RouteMode, RoutingOptions, Settings};
use anyhow::{Context as _, Result, ensure};
use serde::Serialize;
use serde_yaml_ng::{Mapping, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};

const SELF_EXCLUSION_PROCESSES: &str = concat!(
    "io.github.clash-verge-rev.clash-verge-rev;",
    "io.github.clash-verge-rev.clash-verge-rev.dev;",
    "verge-mihomo;verge-mihomo-alpha;clash-verge-service;clash-verge"
);

const BUILTIN_POLICIES: &[&str] = &["DIRECT", "REJECT", "REJECT-DROP", "PASS", "PASS-RULE"];

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MainEndpoint {
    pub port: u16,
    pub user: String,
    pub password: String,
    pub bypass_ports: Vec<u16>,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum RouteKey {
    RuleDefault,
    GlobalNode(String),
    RuleSet(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SecondaryListener {
    pub name: String,
    pub port: u16,
    pub route: RouteKey,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlanResult {
    pub needs_secondary_core: bool,
    pub secondary_listeners: Vec<SecondaryListener>,
    pub secondary_config_yaml: Option<String>,
    pub profile_json: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CliProxyConfig {
    id: String,
    name: String,
    #[serde(rename = "type")]
    proxy_type: &'static str,
    host: &'static str,
    port: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    password: Option<String>,
    send_domain: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CliProxyRule {
    process_names: String,
    target_hosts: String,
    target_ports: String,
    protocol: &'static str,
    action: String,
    enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    include_localhost: Option<bool>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CliProfilePayload {
    name: &'static str,
    proxy_configs: Vec<CliProxyConfig>,
    proxy_rules: Vec<CliProxyRule>,
}

pub fn extract_main_endpoint(config: Option<&Mapping>) -> Option<MainEndpoint> {
    let config = config?;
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
        .find(|port| *port != 0)?;

    let credentials = config
        .get("authentication")
        .and_then(Value::as_sequence)
        .and_then(|entries| {
            entries.iter().filter_map(Value::as_str).find_map(|entry| {
                let (user, password) = entry.split_once(':')?;
                (user.len() <= 255 && password.len() <= 255 && !user.is_empty()).then_some((user, password))
            })
        });
    let (user, password) = credentials.unwrap_or_default();

    Some(MainEndpoint {
        port,
        user: user.into(),
        password: password.into(),
        bypass_ports,
    })
}

pub fn extract_routing_options(config: Option<&Mapping>) -> RoutingOptions {
    let Some(config) = config else {
        return RoutingOptions::default();
    };

    let mut groups = Vec::new();
    let mut seen_groups = HashSet::new();
    if let Some(items) = config.get("proxy-groups").and_then(Value::as_sequence) {
        for item in items {
            if let Some(name) = item.as_mapping().and_then(|m| m.get("name")).and_then(Value::as_str)
                && seen_groups.insert(name.to_owned())
            {
                groups.push(name.to_owned());
            }
        }
    }

    let mut nodes = Vec::new();
    let mut seen_nodes = HashSet::new();
    if let Some(items) = config.get("proxies").and_then(Value::as_sequence) {
        for item in items {
            if let Some(name) = item.as_mapping().and_then(|m| m.get("name")).and_then(Value::as_str)
                && seen_nodes.insert(name.to_owned())
            {
                nodes.push(name.to_owned());
            }
        }
    }

    RoutingOptions { groups, nodes }
}

pub fn collect_required_routes(settings: &Settings) -> Vec<RouteKey> {
    let mut routes = BTreeSet::new();
    for rule in &settings.rules {
        if !rule.enabled || rule.action != Action::Proxy {
            continue;
        }
        match rule.route_mode {
            RouteMode::Default => {}
            RouteMode::Rule => {
                routes.insert(RouteKey::RuleDefault);
            }
            RouteMode::GlobalNode => {
                routes.insert(RouteKey::GlobalNode(rule.route_target.clone()));
            }
            RouteMode::RuleSet => {
                routes.insert(RouteKey::RuleSet(rule.route_target.clone()));
            }
        }
    }
    routes.into_iter().collect()
}

fn sub_rule_key(id: &str) -> String {
    format!("cv_ap_{id}")
}

fn validate_target_exists(config: &Mapping, target: &str) -> Result<()> {
    if BUILTIN_POLICIES.contains(&target) {
        return Ok(());
    }
    let has_providers = config
        .get("proxy-providers")
        .and_then(Value::as_mapping)
        .is_some_and(|map| !map.is_empty());
    if has_providers {
        // Provider-backed proxy names are resolved dynamically by Mihomo at runtime.
        return Ok(());
    }
    let options = extract_routing_options(Some(config));
    let found = options.groups.iter().any(|name| name == target) || options.nodes.iter().any(|name| name == target);
    ensure!(
        found,
        "Proxy node or group \"{target}\" does not exist in the current profile"
    );
    Ok(())
}

fn build_secondary_config(
    runtime_config: &Mapping,
    listeners: &[SecondaryListener],
    rule_sets: &[CustomRuleSet],
) -> Result<String> {
    let mut config = runtime_config.clone();

    config.insert(Value::from("mode"), Value::from("rule"));
    config.insert(Value::from("allow-lan"), Value::from(false));

    for key in [
        "mixed-port",
        "socks-port",
        "port",
        "redir-port",
        "tproxy-port",
        "external-controller",
        "external-controller-unix",
        "external-controller-pipe",
        "external-controller-cors",
        "secret",
        "authentication",
        "listeners",
    ] {
        config.remove(Value::from(key));
    }

    let mut tun = config
        .get("tun")
        .and_then(Value::as_mapping)
        .cloned()
        .unwrap_or_default();
    tun.insert(Value::from("enable"), Value::from(false));
    config.insert(Value::from("tun"), Value::Mapping(tun));

    // Avoid port conflicts with the main instance's local DNS server while keeping internal DNS intact.
    if let Some(Value::Mapping(dns)) = config.get_mut("dns") {
        dns.remove(Value::from("listen"));
    }

    let mut profile = config
        .get("profile")
        .and_then(Value::as_mapping)
        .cloned()
        .unwrap_or_default();
    profile.insert(Value::from("store-selected"), Value::from(false));
    profile.insert(Value::from("store-fake-ip"), Value::from(false));
    config.insert(Value::from("profile"), Value::Mapping(profile));

    let rule_set_map: BTreeMap<&str, &CustomRuleSet> = rule_sets.iter().map(|set| (set.id.as_str(), set)).collect();
    let mut sub_rules = config
        .get("sub-rules")
        .and_then(Value::as_mapping)
        .cloned()
        .unwrap_or_default();

    let mut listener_values = Vec::with_capacity(listeners.len());
    for listener in listeners {
        let mut entry = Mapping::new();
        entry.insert(Value::from("name"), Value::from(listener.name.as_str()));
        entry.insert(Value::from("type"), Value::from("socks"));
        entry.insert(Value::from("port"), Value::from(listener.port));
        entry.insert(Value::from("listen"), Value::from("127.0.0.1"));
        entry.insert(Value::from("udp"), Value::from(true));

        match &listener.route {
            RouteKey::RuleDefault => {}
            RouteKey::GlobalNode(target) => {
                validate_target_exists(runtime_config, target)?;
                entry.insert(Value::from("proxy"), Value::from(target.as_str()));
            }
            RouteKey::RuleSet(id) => {
                let set = rule_set_map
                    .get(id.as_str())
                    .with_context(|| format!("Custom rule set \"{id}\" not found"))?;
                ensure!(!set.rules.is_empty(), "Custom rule set \"{}\" has no rules", set.name);
                let key = sub_rule_key(id);
                let rule_seq = set.rules.iter().map(|line| Value::from(line.as_str())).collect();
                sub_rules.insert(Value::from(key.as_str()), Value::Sequence(rule_seq));
                entry.insert(Value::from("rule"), Value::from(key));
            }
        }
        listener_values.push(Value::Mapping(entry));
    }

    config.insert(Value::from("listeners"), Value::Sequence(listener_values));
    if !sub_rules.is_empty() {
        config.insert(Value::from("sub-rules"), Value::Mapping(sub_rules));
    }

    serde_yaml_ng::to_string(&config).context("Failed to serialize secondary Mihomo configuration")
}

pub fn build_plan(
    settings: &Settings,
    runtime_config: Option<&Mapping>,
    main_endpoint: Option<&MainEndpoint>,
    allocated_ports: &BTreeMap<RouteKey, u16>,
) -> Result<PlanResult> {
    let required_routes = collect_required_routes(settings);
    let needs_secondary_core = !required_routes.is_empty();

    let mut secondary_listeners = Vec::with_capacity(required_routes.len());
    let mut route_proxy_ids: BTreeMap<RouteKey, String> = BTreeMap::new();
    let mut proxy_configs = Vec::new();
    let mut bypass_ports = BTreeSet::new();

    if let Some(main) = main_endpoint {
        for &port in &main.bypass_ports {
            bypass_ports.insert(port);
        }
        bypass_ports.insert(main.port);
    }

    let uses_main_default = settings
        .rules
        .iter()
        .any(|rule| rule.enabled && rule.action == Action::Proxy && rule.route_mode == RouteMode::Default);

    if uses_main_default {
        let main = main_endpoint.context("Main Clash Verge SOCKS5/Mixed port is unavailable")?;
        proxy_configs.push(CliProxyConfig {
            id: "cv-main-default".into(),
            name: "Clash Verge Default".into(),
            proxy_type: "socks5",
            host: "127.0.0.1",
            port: main.port,
            username: (!main.user.is_empty()).then(|| main.user.clone()),
            password: (!main.password.is_empty()).then(|| main.password.clone()),
            send_domain: settings.send_domain_to_proxy,
        });
    }

    for (index, route) in required_routes.into_iter().enumerate() {
        let port = *allocated_ports
            .get(&route)
            .with_context(|| format!("Missing allocated port for route {route:?}"))?;
        bypass_ports.insert(port);
        let listener_name = format!("cv-ap-{index}");
        let proxy_id = format!("cv-route-{index}");
        let display_name = match &route {
            RouteKey::RuleDefault => "Rule Mode".into(),
            RouteKey::GlobalNode(target) => format!("Global: {target}"),
            RouteKey::RuleSet(id) => format!("RuleSet: {id}"),
        };
        proxy_configs.push(CliProxyConfig {
            id: proxy_id.clone(),
            name: display_name,
            proxy_type: "socks5",
            host: "127.0.0.1",
            port,
            username: None,
            password: None,
            send_domain: settings.send_domain_to_proxy,
        });
        route_proxy_ids.insert(route.clone(), proxy_id);
        secondary_listeners.push(SecondaryListener {
            name: listener_name,
            port,
            route,
        });
    }

    ensure!(
        proxy_configs.len() <= 100,
        "ProxyBridge macOS supports at most 100 distinct proxy routes"
    );

    let secondary_config_yaml = if needs_secondary_core {
        let runtime = runtime_config.context("Current runtime profile is unavailable for secondary core")?;
        Some(build_secondary_config(
            runtime,
            &secondary_listeners,
            &settings.rule_sets,
        )?)
    } else {
        None
    };

    let mut proxy_rules = Vec::with_capacity(settings.rules.len() + 2);
    proxy_rules.push(CliProxyRule {
        process_names: SELF_EXCLUSION_PROCESSES.into(),
        target_hosts: "*".into(),
        target_ports: "*".into(),
        protocol: "BOTH",
        action: "DIRECT".into(),
        enabled: true,
        include_localhost: None,
    });
    if !bypass_ports.is_empty() {
        let ports_csv = bypass_ports.iter().map(u16::to_string).collect::<Vec<_>>().join(",");
        proxy_rules.push(CliProxyRule {
            process_names: "*".into(),
            target_hosts: "127.0.0.1;::1;localhost".into(),
            target_ports: ports_csv,
            protocol: "BOTH",
            action: "DIRECT".into(),
            enabled: true,
            // ProxyBridge 4.3.0+ skips loopback targets unless a rule opts in; 4.1.x ignores unknown keys.
            include_localhost: Some(true),
        });
    }

    for rule in settings.rules.iter().filter(|rule| rule.enabled) {
        let action = match rule.action {
            Action::Direct => "DIRECT".into(),
            Action::Block => "BLOCK".into(),
            Action::Proxy => match rule.route_mode {
                RouteMode::Default => "cv-main-default".into(),
                RouteMode::Rule => route_proxy_ids
                    .get(&RouteKey::RuleDefault)
                    .cloned()
                    .context("Missing RuleDefault proxy config")?,
                RouteMode::GlobalNode => route_proxy_ids
                    .get(&RouteKey::GlobalNode(rule.route_target.clone()))
                    .cloned()
                    .context("Missing GlobalNode proxy config")?,
                RouteMode::RuleSet => route_proxy_ids
                    .get(&RouteKey::RuleSet(rule.route_target.clone()))
                    .cloned()
                    .context("Missing RuleSet proxy config")?,
            },
        };
        proxy_rules.push(CliProxyRule {
            process_names: rule.pattern.clone(),
            target_hosts: rule.target_hosts.clone(),
            target_ports: rule.target_ports.clone(),
            protocol: rule.protocol.as_proxybridge(),
            action,
            enabled: true,
            include_localhost: None,
        });
    }

    let payload = CliProfilePayload {
        name: "Clash Verge Application Proxy",
        proxy_configs,
        proxy_rules,
    };
    let profile_json = serde_json::to_string(&payload).context("Failed to serialize ProxyBridge profile")?;

    Ok(PlanResult {
        needs_secondary_core,
        secondary_listeners,
        secondary_config_yaml,
        profile_json,
    })
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::{MainEndpoint, build_plan, collect_required_routes};
    use crate::application_proxy::model::{Action, CustomRuleSet, Protocol, RouteMode, Rule, Settings};
    use serde_yaml_ng::Mapping;
    use std::collections::BTreeMap;

    fn sample_runtime_config() -> Mapping {
        serde_yaml_ng::from_str(
            r"
mode: global
mixed-port: 7897
allow-lan: true
external-controller: 127.0.0.1:9097
tun:
  enable: true
dns:
  enable: true
  listen: 0.0.0.0:1053
proxies:
  - name: Japan-01
    type: ss
  - name: US-01
    type: ss
proxy-groups:
  - name: Proxy
    type: select
    proxies: [Japan-01, US-01]
rules:
  - MATCH,Proxy
",
        )
        .expect("valid yaml")
    }

    #[test]
    fn default_only_rules_do_not_start_secondary_core() {
        let settings = Settings {
            enabled: true,
            send_domain_to_proxy: true,
            rules: vec![Rule {
                id: 1,
                name: "Chrome".into(),
                pattern: "com.google.Chrome".into(),
                target_hosts: "*".into(),
                target_ports: "*".into(),
                protocol: Protocol::Both,
                action: Action::Proxy,
                route_mode: RouteMode::Default,
                route_target: String::new(),
                enabled: true,
            }],
            rule_sets: Vec::new(),
        };
        let main = MainEndpoint {
            port: 7897,
            user: String::new(),
            password: String::new(),
            bypass_ports: vec![7897],
        };
        let plan = build_plan(&settings, Some(&sample_runtime_config()), Some(&main), &BTreeMap::new())
            .expect("plan should build");
        assert!(!plan.needs_secondary_core);
        assert!(plan.secondary_config_yaml.is_none());
        let json: serde_json::Value = serde_json::from_str(&plan.profile_json).expect("valid json");
        assert_eq!(json["proxyConfigs"].as_array().expect("configs").len(), 1);
        assert_eq!(json["proxyConfigs"][0]["port"], 7897);
        let rules = json["proxyRules"].as_array().expect("rules");
        assert_eq!(rules.len(), 3);
        assert!(rules[0].get("includeLocalhost").is_none());
        assert_eq!(rules[1]["targetHosts"], "127.0.0.1;::1;localhost");
        assert_eq!(rules[1]["targetPorts"], "7897");
        assert_eq!(rules[1]["action"], "DIRECT");
        assert_eq!(rules[1]["includeLocalhost"], true);
        assert!(rules[2].get("includeLocalhost").is_none());
    }

    #[test]
    fn profile_json_sets_include_localhost_only_on_mihomo_loopback_direct_rule() {
        let settings = Settings {
            enabled: true,
            send_domain_to_proxy: true,
            rule_sets: Vec::new(),
            rules: vec![
                Rule {
                    id: 1,
                    name: "Local Dev Direct".into(),
                    pattern: "com.example.dev".into(),
                    target_hosts: "127.0.0.1;localhost".into(),
                    target_ports: "3000-3010,8080".into(),
                    protocol: Protocol::Tcp,
                    action: Action::Direct,
                    route_mode: RouteMode::Default,
                    route_target: String::new(),
                    enabled: true,
                },
                Rule {
                    id: 2,
                    name: "Chrome".into(),
                    pattern: "com.google.Chrome".into(),
                    target_hosts: "*".into(),
                    target_ports: "80,443,8000-8080".into(),
                    protocol: Protocol::Both,
                    action: Action::Proxy,
                    route_mode: RouteMode::Default,
                    route_target: String::new(),
                    enabled: true,
                },
                Rule {
                    id: 3,
                    name: "Pinned App".into(),
                    pattern: "com.example.pinned".into(),
                    target_hosts: "*".into(),
                    target_ports: "*".into(),
                    protocol: Protocol::Both,
                    action: Action::Proxy,
                    route_mode: RouteMode::GlobalNode,
                    route_target: "Japan-01".into(),
                    enabled: true,
                },
                Rule {
                    id: 4,
                    name: "Blocked App".into(),
                    pattern: "com.example.blocked".into(),
                    target_hosts: "*".into(),
                    target_ports: "443".into(),
                    protocol: Protocol::Udp,
                    action: Action::Block,
                    route_mode: RouteMode::Default,
                    route_target: String::new(),
                    enabled: true,
                },
            ],
        };

        let routes = collect_required_routes(&settings);
        let mut ports = BTreeMap::new();
        for (idx, route) in routes.into_iter().enumerate() {
            ports.insert(route, 42000 + idx as u16);
        }

        let main = MainEndpoint {
            port: 7897,
            user: String::new(),
            password: String::new(),
            bypass_ports: vec![7890, 7897],
        };

        let plan =
            build_plan(&settings, Some(&sample_runtime_config()), Some(&main), &ports).expect("plan should build");
        let profile: serde_json::Value = serde_json::from_str(&plan.profile_json).expect("valid json");
        let rules = profile["proxyRules"].as_array().expect("rules");
        let expected = vec![
            serde_json::json!({
                "processNames": super::SELF_EXCLUSION_PROCESSES,
                "targetHosts": "*",
                "targetPorts": "*",
                "protocol": "BOTH",
                "action": "DIRECT",
                "enabled": true,
            }),
            serde_json::json!({
                "processNames": "*",
                "targetHosts": "127.0.0.1;::1;localhost",
                "targetPorts": "7890,7897,42000",
                "protocol": "BOTH",
                "action": "DIRECT",
                "enabled": true,
                "includeLocalhost": true,
            }),
            serde_json::json!({
                "processNames": "com.example.dev",
                "targetHosts": "127.0.0.1;localhost",
                "targetPorts": "3000-3010,8080",
                "protocol": "TCP",
                "action": "DIRECT",
                "enabled": true,
            }),
            serde_json::json!({
                "processNames": "com.google.Chrome",
                "targetHosts": "*",
                "targetPorts": "80,443,8000-8080",
                "protocol": "BOTH",
                "action": "cv-main-default",
                "enabled": true,
            }),
            serde_json::json!({
                "processNames": "com.example.pinned",
                "targetHosts": "*",
                "targetPorts": "*",
                "protocol": "BOTH",
                "action": "cv-route-0",
                "enabled": true,
            }),
            serde_json::json!({
                "processNames": "com.example.blocked",
                "targetHosts": "*",
                "targetPorts": "443",
                "protocol": "UDP",
                "action": "BLOCK",
                "enabled": true,
            }),
        ];
        assert_eq!(rules, &expected);
    }

    #[test]
    fn mixed_per_app_routes_generate_deduplicated_secondary_listeners_and_sub_rules() {
        let settings = Settings {
            enabled: true,
            send_domain_to_proxy: true,
            rule_sets: vec![CustomRuleSet {
                id: "ai".into(),
                name: "AI Rules".into(),
                rules: vec!["DOMAIN-SUFFIX,openai.com,US-01".into(), "MATCH,DIRECT".into()],
            }],
            rules: vec![
                Rule {
                    id: 1,
                    name: "App A".into(),
                    pattern: "com.example.appa".into(),
                    target_hosts: "*".into(),
                    target_ports: "*".into(),
                    protocol: Protocol::Both,
                    action: Action::Proxy,
                    route_mode: RouteMode::Rule,
                    route_target: String::new(),
                    enabled: true,
                },
                Rule {
                    id: 2,
                    name: "App B1".into(),
                    pattern: "com.example.appb1".into(),
                    target_hosts: "*".into(),
                    target_ports: "*".into(),
                    protocol: Protocol::Both,
                    action: Action::Proxy,
                    route_mode: RouteMode::GlobalNode,
                    route_target: "Japan-01".into(),
                    enabled: true,
                },
                Rule {
                    id: 3,
                    name: "App B2".into(),
                    pattern: "com.example.appb2".into(),
                    target_hosts: "*".into(),
                    target_ports: "*".into(),
                    protocol: Protocol::Tcp,
                    action: Action::Proxy,
                    route_mode: RouteMode::GlobalNode,
                    route_target: "Japan-01".into(),
                    enabled: true,
                },
                Rule {
                    id: 4,
                    name: "App C".into(),
                    pattern: "com.example.appc".into(),
                    target_hosts: "*".into(),
                    target_ports: "*".into(),
                    protocol: Protocol::Both,
                    action: Action::Proxy,
                    route_mode: RouteMode::RuleSet,
                    route_target: "ai".into(),
                    enabled: true,
                },
            ],
        };

        let routes = collect_required_routes(&settings);
        assert_eq!(routes.len(), 3);
        let mut ports = BTreeMap::new();
        for (idx, route) in routes.into_iter().enumerate() {
            ports.insert(route, 41000 + idx as u16);
        }

        let main = MainEndpoint {
            port: 7897,
            user: String::new(),
            password: String::new(),
            bypass_ports: vec![7897],
        };

        let plan =
            build_plan(&settings, Some(&sample_runtime_config()), Some(&main), &ports).expect("plan should build");
        assert!(plan.needs_secondary_core);
        assert_eq!(plan.secondary_listeners.len(), 3);

        let yaml_str = plan.secondary_config_yaml.expect("secondary yaml");
        let secondary: Mapping = serde_yaml_ng::from_str(&yaml_str).expect("valid yaml");
        assert_eq!(secondary["mode"], "rule");
        assert_eq!(secondary["allow-lan"], false);
        assert_eq!(secondary["tun"]["enable"], false);
        assert!(secondary.get("mixed-port").is_none());
        assert!(secondary["dns"].as_mapping().expect("dns").get("listen").is_none());
        assert_eq!(secondary["listeners"].as_sequence().expect("listeners").len(), 3);
        assert_eq!(
            secondary["sub-rules"]["cv_ap_ai"]
                .as_sequence()
                .expect("sub-rules")
                .len(),
            2
        );

        let profile: serde_json::Value = serde_json::from_str(&plan.profile_json).expect("valid json");
        let rules = profile["proxyRules"].as_array().expect("rules");
        // 2 leading guard rules + 4 user rules
        assert_eq!(rules.len(), 6);
        // App B1 and App B2 share the same proxy config ID for Japan-01
        assert_eq!(rules[3]["action"], rules[4]["action"]);
        assert_ne!(rules[2]["action"], rules[3]["action"]);
        assert_ne!(rules[3]["action"], rules[5]["action"]);
    }
}
