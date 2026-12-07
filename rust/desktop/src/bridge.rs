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
    "setTheme",
    "getUpdateState",
    "setUpdateChannel",
    "checkForUpdate",
    "downloadUpdate",
    "installUpdate",
    "pickProjectFavicon",
    "pickThemeFiles",
    "getConnectionCatalog",
    "setConnectionCatalog",
];

/// Members of grouped objects implemented in Rust.
pub const IMPLEMENTED_GROUPED: &[&str] = &["webLinks.setReady", "appActivation.setReady"];

/// packages/shared PROJECT_FAVICON_EXTENSIONS (image previews plus .icns); a test keeps it in sync.
pub const PROJECT_FAVICON_EXTENSIONS: &[&str] = &[
    "avif", "bmp", "gif", "ico", "heic", "heif", "jpeg", "jpg", "png", "svg", "tif", "tiff", "webp", "icns",
];
const PICKED_THEME_FILE_MAX_BYTES: u64 = 256 * 1024;

/// Upstream pickThemeFiles: oversized or unreadable files come back with empty text.
pub fn picked_theme_file(path: &std::path::Path) -> Value {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    match std::fs::metadata(path) {
        Ok(meta) if meta.len() > PICKED_THEME_FILE_MAX_BYTES => json!({ "name": name, "size": meta.len(), "text": "" }),
        Ok(meta) => match std::fs::read_to_string(path) {
            Ok(text) => json!({ "name": name, "size": meta.len(), "text": text }),
            Err(_) => json!({ "name": name, "size": 0, "text": "" }),
        },
        Err(_) => json!({ "name": name, "size": 0, "text": "" }),
    }
}

fn runtime_arch(arch: &str) -> &'static str {
    match arch {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        _ => "other",
    }
}

fn running_under_rosetta() -> bool {
    std::process::Command::new("sysctl")
        .args(["-n", "sysctl.proc_translated"])
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "1")
}

/// Upstream's `createInitialDesktopUpdateState` for a build without an updater.
pub fn disabled_update_state(channel: &str) -> Value {
    let translated = running_under_rosetta();
    let app_arch = runtime_arch(std::env::consts::ARCH);
    json!({
        "enabled": false,
        "status": "disabled",
        "channel": channel,
        "currentVersion": env!("CARGO_PKG_VERSION"),
        "hostArch": if translated { "arm64" } else { app_arch },
        "appArch": app_arch,
        "runningUnderArm64Translation": translated,
        "availableVersion": null,
        "downloadedVersion": null,
        "releaseNotes": [],
        "omittedReleaseCount": 0,
        "downloadPercent": null,
        "checkedAt": null,
        "message": null,
        "errorContext": null,
        "canRetry": false,
    })
}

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
    bootstrap_secret: String,
    pub state_dir: PathBuf,
    bearer: Mutex<Option<crate::auth::BearerToken>>,
    update_channel: Mutex<String>,
    catalog: std::sync::OnceLock<crate::catalog::CatalogStore>,
}

/// What `getLocalEnvironmentBootstraps` returns: one primary environment,
/// shaped like upstream's DesktopEnvironmentBootstrap, with the current window's token.
pub fn local_environment_bootstraps(gateway_port: u16, bootstrap_secret: &str) -> Value {
    json!([{
        "id": "primary",
        "label": "Local environment",
        "runningDistro": null,
        "httpBaseUrl": format!("http://127.0.0.1:{gateway_port}/"),
        "wsBaseUrl": format!("ws://127.0.0.1:{gateway_port}/"),
        "bootstrapToken": crate::token::current(bootstrap_secret),
    }])
}

impl Shell {
    pub fn new(backend_http_url: String, bootstrap_secret: String, state_dir: PathBuf) -> Self {
        let channel = std::fs::read_to_string(state_dir.join("desktop/update-channel"))
            .ok()
            .map(|c| c.trim().to_owned())
            .filter(|c| c == "latest" || c == "nightly")
            .unwrap_or_else(|| "latest".to_owned());
        Self { backend_http_url, bootstrap_secret, state_dir, bearer: Mutex::new(None), update_channel: Mutex::new(channel), catalog: std::sync::OnceLock::new() }
    }

    fn client_settings_path(&self) -> PathBuf {
        self.state_dir.join("desktop/client-settings.json")
    }

    /// Opened on first use so the Keychain is only touched when the UI asks.
    fn catalog(&self) -> &crate::catalog::CatalogStore {
        self.catalog.get_or_init(|| crate::catalog::CatalogStore::open(self.state_dir.join("desktop/connection-catalog.json")))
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

const WEBVIEW_LOG_MAX_BYTES: u64 = 2 * 1024 * 1024;

/// Web-view console errors, warnings and uncaught errors, written to
/// <home>/logs/webview.log so a failure in the UI leaves evidence.
#[tauri::command]
pub fn bridge_log(shell: tauri::State<'_, Arc<Shell>>, level: String, message: String) {
    use std::io::Write;
    let path = shell.state_dir.join("logs/webview.log");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > WEBVIEW_LOG_MAX_BYTES) {
        let _ = std::fs::write(&path, b"[log truncated]\n");
    }
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let message: String = message.chars().take(8000).collect();
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(file, "{secs} {level}: {message}");
    }
}

/// Opens a vetted URL with macOS `open` off the async runtime.
pub async fn open_url(url: url::Url) -> bool {
    tokio::task::spawn_blocking(move || std::process::Command::new("open").arg(url.as_str()).status().is_ok_and(|s| s.success()))
        .await
        .unwrap_or(false)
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
            if let Some(bearer) = cached.as_ref().filter(|b| std::time::Instant::now() < b.refresh_after) {
                return Ok(json!(bearer.token));
            }
            // Secret-backed servers accept the current window's token; the launch one may be stale.
            let credential = crate::token::current(&shell.bootstrap_secret);
            let bearer = crate::auth::exchange(&shell.backend_http_url, &credential, Duration::from_secs(60)).await?;
            let token = bearer.token.clone();
            *cached = Some(bearer);
            Ok(json!(token))
        }
        // The server writes its environment id under <home>/userdata (apps/server/src/config.ts).
        "getHostEnvironmentId" => Ok(std::fs::read_to_string(shell.state_dir.join("userdata/environment-id"))
            .ok()
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty())
            .map_or(Value::Null, Value::String)),
        "getDatabaseMigrationProgress" => Ok(Value::Null),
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
            Ok(json!(open_url(url).await))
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
        "getConnectionCatalog" => {
            let store = shell.clone();
            let catalog = tokio::task::spawn_blocking(move || store.catalog().get()).await.map_err(|e| e.to_string())?;
            Ok(catalog.map_or(Value::Null, Value::String))
        }
        "setConnectionCatalog" => {
            let catalog = arg(&args, 0).as_str().ok_or("catalog must be a string")?.to_owned();
            let claim = arg(&args, 1).as_str().map(str::to_owned);
            let store = shell.clone();
            let stored = tokio::task::spawn_blocking(move || store.catalog().set(&catalog, claim.as_deref()))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            Ok(json!(stored))
        }
        // rscode does not register deep links or activation requests yet, so
        // there is never anything queued to deliver once the page is ready.
        "webLinks.setReady" | "appActivation.setReady" => Ok(Value::Null),
        "pickProjectFavicon" => {
            let initial = arg(&args, 0).as_str().map(PathBuf::from);
            let (tx, rx) = tokio::sync::oneshot::channel();
            let mut dialog = window.app_handle().dialog().file().add_filter("Images", PROJECT_FAVICON_EXTENSIONS);
            if let Some(path) = initial {
                dialog = if path.is_dir() { dialog.set_directory(path) } else { dialog.set_file_name(path.display().to_string()) };
            }
            dialog.set_parent(&window).pick_file(move |picked| {
                let _ = tx.send(picked.and_then(|p| p.into_path().ok()));
            });
            let picked = rx.await.map_err(|e| e.to_string())?;
            Ok(picked.map_or(Value::Null, |p| json!(p.display().to_string())))
        }
        "pickThemeFiles" => {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let mut dialog = window.app_handle().dialog().file().add_filter("JSON", &["json"]);
            let extensions = PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".vscode/extensions");
            if extensions.is_dir() {
                dialog = dialog.set_directory(extensions);
            }
            dialog.set_parent(&window).pick_files(move |picked| {
                let paths: Vec<PathBuf> = picked.unwrap_or_default().into_iter().filter_map(|p| p.into_path().ok()).collect();
                let _ = tx.send(paths);
            });
            let paths = rx.await.map_err(|e| e.to_string())?;
            if paths.is_empty() {
                return Ok(Value::Null);
            }
            Ok(Value::Array(paths.iter().map(|p| picked_theme_file(p)).collect()))
        }
        "setNotificationBadge" => {
            let count = arg(&args, 0).get("count").and_then(Value::as_i64).unwrap_or(0);
            window.set_badge_count((count > 0).then_some(count)).map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        // A missing or unreadable file means no saved settings, as upstream treats it.
        "getClientSettings" => Ok(std::fs::read_to_string(shell.client_settings_path())
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or(Value::Null)),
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
        "setTheme" => {
            let theme = match arg(&args, 0).as_str() {
                Some("light") => Some(tauri::Theme::Light),
                Some("dark") => Some(tauri::Theme::Dark),
                Some("system") => None,
                other => return Err(format!("invalid theme {other:?}")),
            };
            window.set_theme(theme).map_err(|e| e.to_string())?;
            Ok(Value::Null)
        }
        // rscode ships no auto-updater: answer exactly as upstream does when its updater is off.
        "getUpdateState" => Ok(disabled_update_state(&shell.update_channel.lock().await)),
        "setUpdateChannel" => {
            let channel = match arg(&args, 0).as_str() {
                Some(c @ ("latest" | "nightly")) => c.to_owned(),
                other => return Err(format!("invalid update channel {other:?}")),
            };
            let path = shell.state_dir.join("desktop/update-channel");
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
            }
            std::fs::write(&path, &channel).map_err(|e| e.to_string())?;
            *shell.update_channel.lock().await = channel.clone();
            Ok(disabled_update_state(&channel))
        }
        "checkForUpdate" => Ok(json!({ "checked": false, "state": disabled_update_state(&shell.update_channel.lock().await) })),
        "downloadUpdate" | "installUpdate" => Ok(json!({
            "accepted": false,
            "completed": false,
            "state": disabled_update_state(&shell.update_channel.lock().await),
        })),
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

    #[test]
    fn favicon_extensions_match_upstream_shared_list() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let preview = std::fs::read_to_string(root.join("packages/shared/src/mediaPreview.ts")).unwrap();
        let start = preview.find("WORKSPACE_IMAGE_PREVIEW_EXTENSIONS = [").unwrap();
        let block = &preview[start..start + preview[start..].find("] as const").unwrap()];
        let mut upstream: Vec<String> = block.split('"').skip(1).step_by(2).map(|e| e.trim_start_matches('.').to_owned()).collect();
        let favicon = std::fs::read_to_string(root.join("packages/shared/src/projectFavicon.ts")).unwrap();
        assert!(favicon.contains("[...WORKSPACE_IMAGE_PREVIEW_EXTENSIONS, \".icns\"]"), "upstream favicon list changed shape");
        upstream.push("icns".into());
        assert_eq!(PROJECT_FAVICON_EXTENSIONS, upstream.iter().map(String::as_str).collect::<Vec<_>>().as_slice());
    }

    #[test]
    fn theme_files_follow_upstream_size_rules() {
        let dir = std::env::temp_dir().join(format!("rscode-theme-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let small = dir.join("small.json");
        std::fs::write(&small, "{}").unwrap();
        let big = dir.join("big.json");
        std::fs::write(&big, vec![b' '; (PICKED_THEME_FILE_MAX_BYTES + 1) as usize]).unwrap();
        assert_eq!(picked_theme_file(&small), json!({ "name": "small.json", "size": 2, "text": "{}" }));
        assert_eq!(picked_theme_file(&big)["text"], "");
        assert_eq!(picked_theme_file(&big)["size"], PICKED_THEME_FILE_MAX_BYTES + 1);
        assert_eq!(picked_theme_file(&dir.join("missing.json")), json!({ "name": "missing.json", "size": 0, "text": "" }));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Field set of upstream DesktopUpdateStateSchema (required keys).
    #[test]
    fn disabled_update_state_has_upstream_fields() {
        let state = disabled_update_state("latest");
        let keys: Vec<&str> = state.as_object().unwrap().keys().map(String::as_str).collect();
        for key in [
            "enabled", "status", "channel", "currentVersion", "hostArch", "appArch", "runningUnderArm64Translation",
            "availableVersion", "downloadedVersion", "releaseNotes", "omittedReleaseCount", "downloadPercent",
            "checkedAt", "message", "errorContext", "canRetry",
        ] {
            assert!(keys.contains(&key), "missing {key}");
        }
        assert_eq!(keys.len(), 16, "no extra keys beyond the schema");
        assert_eq!(state["status"], "disabled");
        assert!(["arm64", "x64", "other"].contains(&state["appArch"].as_str().unwrap()));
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
        for id in IMPLEMENTED_GROUPED {
            let (group, member) = id.split_once('.').unwrap();
            let entry = spec.iter().find(|m| m["name"] == group).unwrap_or_else(|| panic!("{group} missing"));
            assert!(entry["members"].as_array().unwrap().iter().any(|m| m["name"] == member && m["kind"] == "async"), "{id}");
        }
    }
}
