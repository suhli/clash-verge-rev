use super::model::InstalledApp;
use std::path::Path;

pub fn parse_info_plist_json(bytes: &[u8], app_path: &Path) -> Option<InstalledApp> {
    let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let bundle_id = value.get("CFBundleIdentifier")?.as_str()?.trim();
    if bundle_id.is_empty() {
        return None;
    }
    let fallback_name = app_path.file_stem().and_then(|stem| stem.to_str()).unwrap_or(bundle_id);
    let name = value
        .get("CFBundleDisplayName")
        .or_else(|| value.get("CFBundleName"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .unwrap_or(fallback_name);

    Some(InstalledApp {
        name: name.to_owned(),
        bundle_id: bundle_id.to_owned(),
        path: app_path.to_string_lossy().into_owned(),
    })
}

#[cfg(target_os = "macos")]
pub fn installed_apps() -> Vec<InstalledApp> {
    use std::{collections::BTreeMap, path::PathBuf, process::Command};

    let mut roots = vec![PathBuf::from("/Applications"), PathBuf::from("/System/Applications")];
    if let Some(home) = ::dirs::home_dir() {
        roots.push(home.join("Applications"));
    }

    let mut bundles = Vec::new();
    for root in roots {
        collect_app_bundles(&root, 2, &mut bundles);
    }

    let mut seen: BTreeMap<String, InstalledApp> = BTreeMap::new();
    for app_path in bundles {
        let plist = app_path.join("Contents").join("Info.plist");
        if !plist.is_file() {
            continue;
        }
        let Ok(output) = Command::new("/usr/bin/plutil")
            .args(["-convert", "json", "-o", "-"])
            .arg(&plist)
            .output()
        else {
            continue;
        };
        if !output.status.success() {
            continue;
        }
        if let Some(app) = parse_info_plist_json(&output.stdout, &app_path) {
            seen.entry(app.bundle_id.to_lowercase()).or_insert(app);
        }
    }

    let mut apps: Vec<InstalledApp> = seen.into_values().collect();
    apps.sort_by(|left, right| {
        left.name
            .to_lowercase()
            .cmp(&right.name.to_lowercase())
            .then_with(|| left.bundle_id.cmp(&right.bundle_id))
    });
    apps
}

#[cfg(target_os = "macos")]
fn collect_app_bundles(dir: &Path, depth: u8, out: &mut Vec<std::path::PathBuf>) {
    if depth == 0 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("app")) {
            out.push(path);
        } else if depth > 1 && path.is_dir() {
            collect_app_bundles(&path, depth - 1, out);
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::parse_info_plist_json;
    use std::path::Path;

    #[test]
    fn parses_bundle_identifier_and_display_name() {
        let json = br#"{"CFBundleIdentifier":"com.google.Chrome","CFBundleDisplayName":"Google Chrome"}"#;
        let app = parse_info_plist_json(json, Path::new("/Applications/Google Chrome.app")).expect("should parse app");
        assert_eq!(app.bundle_id, "com.google.Chrome");
        assert_eq!(app.name, "Google Chrome");
    }
}
