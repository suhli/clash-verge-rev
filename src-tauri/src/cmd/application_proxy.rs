use super::CmdResult;
#[cfg(all(target_os = "macos", feature = "proxybridge-macos"))]
use super::StringifyErr as _;

#[derive(serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(transparent)]
pub struct AppProxyJson(#[specta(type = crate::ipc::JsonValue)] pub serde_json::Value);

#[tauri::command]
#[specta::specta]
pub async fn get_application_proxy() -> CmdResult<Option<AppProxyJson>> {
    #[cfg(all(target_os = "macos", feature = "proxybridge-macos"))]
    return crate::application_proxy::view()
        .await
        .map(|value| Some(AppProxyJson(value)))
        .stringify_err();
    #[cfg(not(all(target_os = "macos", feature = "proxybridge-macos")))]
    Ok(None)
}

#[tauri::command]
#[specta::specta]
pub async fn save_application_proxy(settings: AppProxyJson) -> CmdResult<AppProxyJson> {
    #[cfg(all(target_os = "macos", feature = "proxybridge-macos"))]
    return crate::application_proxy::save_settings(settings.0)
        .await
        .map(AppProxyJson)
        .stringify_err();
    #[cfg(not(all(target_os = "macos", feature = "proxybridge-macos")))]
    {
        let _ = settings;
        Err("Application proxy is unavailable in this build".into())
    }
}

#[tauri::command]
#[specta::specta]
pub async fn list_application_proxy_apps() -> CmdResult<AppProxyJson> {
    #[cfg(all(target_os = "macos", feature = "proxybridge-macos"))]
    return crate::application_proxy::apps().await.map(AppProxyJson).stringify_err();
    #[cfg(not(all(target_os = "macos", feature = "proxybridge-macos")))]
    Err("Application proxy is unavailable in this build".into())
}

#[tauri::command]
#[specta::specta]
pub async fn check_proxybridge_update() -> CmdResult<AppProxyJson> {
    #[cfg(all(target_os = "macos", feature = "proxybridge-macos"))]
    return crate::application_proxy::check_dependency_update()
        .await
        .map(AppProxyJson)
        .stringify_err();
    #[cfg(not(all(target_os = "macos", feature = "proxybridge-macos")))]
    Err("Application proxy is unavailable in this build".into())
}

#[tauri::command]
#[specta::specta]
pub async fn download_proxybridge_installer(version: Option<String>) -> CmdResult<AppProxyJson> {
    #[cfg(all(target_os = "macos", feature = "proxybridge-macos"))]
    return crate::application_proxy::download_dependency(version)
        .await
        .map(AppProxyJson)
        .stringify_err();
    #[cfg(not(all(target_os = "macos", feature = "proxybridge-macos")))]
    {
        let _ = version;
        Err("Application proxy is unavailable in this build".into())
    }
}

#[tauri::command]
#[specta::specta]
pub async fn cancel_proxybridge_download() -> CmdResult<AppProxyJson> {
    #[cfg(all(target_os = "macos", feature = "proxybridge-macos"))]
    return crate::application_proxy::cancel_dependency_download()
        .await
        .map(AppProxyJson)
        .stringify_err();
    #[cfg(not(all(target_os = "macos", feature = "proxybridge-macos")))]
    Err("Application proxy is unavailable in this build".into())
}

#[tauri::command]
#[specta::specta]
pub async fn install_proxybridge_package() -> CmdResult<AppProxyJson> {
    #[cfg(all(target_os = "macos", feature = "proxybridge-macos"))]
    return crate::application_proxy::install_dependency()
        .await
        .map(AppProxyJson)
        .stringify_err();
    #[cfg(not(all(target_os = "macos", feature = "proxybridge-macos")))]
    Err("Application proxy is unavailable in this build".into())
}

#[tauri::command]
#[specta::specta]
pub async fn request_proxybridge_extension_approval() -> CmdResult<AppProxyJson> {
    #[cfg(all(target_os = "macos", feature = "proxybridge-macos"))]
    return crate::application_proxy::request_extension_approval()
        .await
        .map(AppProxyJson)
        .stringify_err();
    #[cfg(not(all(target_os = "macos", feature = "proxybridge-macos")))]
    Err("Application proxy is unavailable in this build".into())
}

#[tauri::command]
#[specta::specta]
pub async fn open_proxybridge_extension_settings() -> CmdResult<()> {
    #[cfg(all(target_os = "macos", feature = "proxybridge-macos"))]
    return crate::application_proxy::open_extension_settings()
        .await
        .stringify_err();
    #[cfg(not(all(target_os = "macos", feature = "proxybridge-macos")))]
    Err("Application proxy is unavailable in this build".into())
}
