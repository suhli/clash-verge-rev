use super::CmdResult;
#[cfg(all(target_os = "macos", feature = "proxybridge-macos"))]
use super::StringifyErr as _;
use serde_json::Value;

#[tauri::command]
#[specta::specta]
pub async fn get_application_proxy() -> CmdResult<Option<Value>> {
    #[cfg(all(target_os = "macos", feature = "proxybridge-macos"))]
    return crate::application_proxy::view().await.map(Some).stringify_err();
    #[cfg(not(all(target_os = "macos", feature = "proxybridge-macos")))]
    Ok(None)
}

#[tauri::command]
#[specta::specta]
pub async fn save_application_proxy(settings: Value) -> CmdResult<Value> {
    #[cfg(all(target_os = "macos", feature = "proxybridge-macos"))]
    return crate::application_proxy::save_settings(settings).await.stringify_err();
    #[cfg(not(all(target_os = "macos", feature = "proxybridge-macos")))]
    {
        let _ = settings;
        Err("Application proxy is unavailable in this build".into())
    }
}

#[tauri::command]
#[specta::specta]
pub async fn list_application_proxy_apps() -> CmdResult<Value> {
    #[cfg(all(target_os = "macos", feature = "proxybridge-macos"))]
    return crate::application_proxy::apps().await.stringify_err();
    #[cfg(not(all(target_os = "macos", feature = "proxybridge-macos")))]
    Err("Application proxy is unavailable in this build".into())
}
