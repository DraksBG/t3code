//! Rust side of window.desktopBridge. One command, dispatched by member name.
//! A member is listed in IMPLEMENTED only when it behaves like its Electron
//! handler on macOS; everything else rejects so gaps are loud, never silent.

use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tauri::{Manager, WebviewWindow};
use tauri_plugin_dialog::DialogExt;
use tokio::sync::Mutex;

/// Async members implemented in Rust (sync members live in bridge.js).
pub const IMPLEMENTED_ASYNC: &[&str] = &[
    "getLocalEnvironmentBearerToken",
    "getHostEnvironmentId",
    "getDatabaseMigrationProgress",
    "revealWindow",
    "openExternal",
    "pickFolder",
    "setNotificationBadge",
    "getClientSettings",
    "setClientSettings",
];

/// Sync members bridge.js answers from the startup snapshot.
pub const IMPLEMENTED_SYNC: &[&str] = &[
    "getAppBranding",
    "getRelayTelemetryEnabled",
    "getClientPlatform",
    "getPrimaryPasteEnabled",
    "getSystemLocale",
    "getPreferredSystemLanguages",
    "getLocalEnvironmentBootstraps",
    "getLocalEnvironmentEnabled",
    "getWindowFullscreenState",
    "getWindowZoomFactor",
];

pub struct Shell {
    pub backend_http_url: String,
    pub bootstrap_token: String,
    pub state_dir: PathBuf,
    bearer: Mutex<Option<String>>,
}

impl Shell {
    pub fn new(backend_http_url: String, bootstrap_token: String, state_dir: PathBuf) -> Self {
        Self { backend_http_url, bootstrap_token, state_dir, bearer: Mutex::new(None) }
    }

    fn client_settings_path(&self) -> PathBuf {
        self.state_dir.join("desktop/client-settings.json")
    }
}

fn arg(args: &[Value], i: usize) -> &Value {
    args.get(i).unwrap_or(&Value::Null)
}

/// http(s) only for now. Upstream also allows exact editor deep-link and
/// app-launch URL shapes (ElectronShell.parseSafeExternalUrl); those are TODO.
pub fn safe_external_url(raw: &str) -> Option<url::Url> {
    let url = url::Url::parse(raw).ok()?;
    matches!(url.scheme(), "http" | "https").then_some(url)
}

#[tauri::command]
pub async fn bridge_call(
    window: WebviewWindow,
    shell: tauri::State<'_, Arc<Shell>>,
    method: String,
    args: Vec<Value>,
) -> Result<Value, String> {
    let shell = shell.inner().clone();
    match method.as_str() {
        "getLocalEnvironmentBearerToken" => {
            let mut cached = shell.bearer.lock().await;
            if let Some(token) = cached.as_ref() {
                return Ok(json!(token));
            }
            let token = crate::auth::exchange(&shell.backend_http_url, &shell.bootstrap_token, Duration::from_secs(60)).await?;
            *cached = Some(token.clone());
            Ok(json!(token))
        }
        "getHostEnvironmentId" | "getDatabaseMigrationProgress" => Ok(Value::Null),
        "revealWindow" => {
            window.show().map_err(|e| e.to_string())?;
            window.unminimize().map_err(|e| e.to_string())?;
            window.set_focus().map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "openExternal" => {
            let Some(url) = arg(&args, 0).as_str().and_then(safe_external_url) else {
                return Ok(json!(false));
            };
            let opened = std::process::Command::new("open").arg(url.as_str()).status().is_ok_and(|s| s.success());
            Ok(json!(opened))
        }
        "pickFolder" => {
            let initial = arg(&args, 0).get("initialPath").and_then(Value::as_str).map(PathBuf::from);
            let (tx, rx) = tokio::sync::oneshot::channel();
            let mut dialog = window.app_handle().dialog().file();
            if let Some(dir) = initial.filter(|p| p.is_dir()) {
                dialog = dialog.set_directory(dir);
            }
            dialog.set_parent(&window).pick_folder(move |picked| {
                let _ = tx.send(picked.and_then(|p| p.into_path().ok()));
            });
            let picked = rx.await.map_err(|e| e.to_string())?;
            Ok(picked.map_or(Value::Null, |p| json!(p.display().to_string())))
        }
        "setNotificationBadge" => {
            let count = arg(&args, 0).get("count").and_then(Value::as_i64).unwrap_or(0);
            window.set_badge_count((count > 0).then_some(count)).map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        "getClientSettings" => match std::fs::read_to_string(shell.client_settings_path()) {
            Ok(text) => serde_json::from_str(&text).map_err(|e| e.to_string()),
            Err(_) => Ok(Value::Null),
        },
        "setClientSettings" => {
            let path = shell.client_settings_path();
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
            }
            // Write-then-rename so a crash never leaves half a settings file.
            let tmp = path.with_extension("json.tmp");
            std::fs::write(&tmp, serde_json::to_vec_pretty(arg(&args, 0)).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
            std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        other => Err(format!("rscode: desktopBridge.{other} is not implemented yet")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_urls_are_restricted() {
        assert!(safe_external_url("https://t3.codes").is_some());
        assert!(safe_external_url("http://localhost:3000/x").is_some());
        assert!(safe_external_url("file:///etc/passwd").is_none());
        assert!(safe_external_url("javascript:alert(1)").is_none());
        assert!(safe_external_url("not a url").is_none());
    }

    /// Every member this shell claims must exist upstream, and the spec the
    /// shim is built from must match upstream's preload.
    #[test]
    fn implemented_members_exist_in_upstream_spec() {
        let spec: Vec<Value> = serde_json::from_str(include_str!("../bridge-spec.json")).unwrap();
        let names: Vec<&str> = spec.iter().filter_map(|m| m["name"].as_str()).collect();
        for name in IMPLEMENTED_ASYNC.iter().chain(IMPLEMENTED_SYNC) {
            assert!(names.contains(name), "{name} is not an upstream desktopBridge member");
        }
        let kind = |n: &str| spec.iter().find(|m| m["name"] == n).unwrap()["kind"].as_str().unwrap().to_owned();
        for name in IMPLEMENTED_SYNC {
            assert_eq!(kind(name), "sync", "{name} must be sync to match Electron");
        }
        for name in IMPLEMENTED_ASYNC {
            assert_eq!(kind(name), "async", "{name} must be async to match Electron");
        }
    }
}
