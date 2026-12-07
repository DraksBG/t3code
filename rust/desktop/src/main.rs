//! rscode: the T3 Code desktop app on Tauri.
//!
//! Startup mirrors the Electron app: start the upstream Node server with a
//! bootstrap on fd 3, put the Rust gateway in front of it, then open the
//! upstream web UI with window.desktopBridge injected.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod assets;
mod auth;
mod backend;
mod bridge;
mod token;

use backend::{BackendSpec, Bootstrap, Supervisor};
use gateway::{ForceNode, Gateway, GatewayConfig};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tauri::webview::NewWindowResponse;
use tauri::{Emitter, Manager, WebviewUrl, WebviewWindowBuilder};

const BRIDGE_JS: &str = include_str!("../bridge.js");
const BRIDGE_SPEC: &str = include_str!("../bridge-spec.json");
/// Node versions upstream's server supports (apps/server/package.json engines).
const NODE_ENGINES: &str = "^22.16 || ^23.11 || >=24.10";

/// Dev builds run against the checkout; env vars override for packaging and tests.
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).map(PathBuf::from)
}

fn user_home() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into()))
}

/// Shows a native alert and exits. Used before Tauri is up, where a panic
/// would just make the app vanish.
fn fatal(message: &str) -> ! {
    tracing::error!(message);
    let script = format!("display alert \"rscode could not start\" message {:?} as critical", message);
    let _ = std::process::Command::new("osascript").args(["-e", &script]).status();
    std::process::exit(1);
}

fn alert_later(message: String) {
    let script = format!("display alert \"rscode\" message {:?} as critical", message);
    let _ = std::process::Command::new("osascript").args(["-e", &script]).spawn();
}

fn node_version_supported(version: &str) -> bool {
    let mut parts = version.trim().trim_start_matches('v').split('.').map(|p| p.parse::<u32>().unwrap_or(0));
    let (major, minor) = (parts.next().unwrap_or(0), parts.next().unwrap_or(0));
    major > 24 || (major == 24 && minor >= 10) || (major == 23 && minor >= 11) || (major == 22 && minor >= 16)
}

/// Apps opened from Finder get launchd's minimal PATH; nvm and most PATH
/// setup live in ~/.zshrc, which only an interactive login shell reads.
fn resolve_node() -> Result<PathBuf, String> {
    let node = env_path("RSCODE_NODE").or_else(|| {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
        let out = std::process::Command::new(shell).args(["-ilc", "command -v node"]).output().ok()?;
        // Interactive shells may print banners first; the path is the last line.
        String::from_utf8_lossy(&out.stdout).lines().map(str::trim).rfind(|l| l.starts_with('/')).map(PathBuf::from)
    });
    let node = node.ok_or("Node.js was not found. Install Node 24 (for example with nvm) or set RSCODE_NODE.")?;
    let version = std::process::Command::new(&node)
        .args(["-p", "process.versions.node"])
        .output()
        .map_err(|e| format!("Could not run {}: {e}", node.display()))?;
    let version = String::from_utf8_lossy(&version.stdout).trim().to_owned();
    if !node_version_supported(&version) {
        return Err(format!("{} is Node {version}; the server needs {NODE_ENGINES}.", node.display()));
    }
    Ok(node)
}

/// rscode's home. Refuses upstream's: ~/.t3 is the user's live T3 Code install.
fn resolve_home() -> Result<PathBuf, String> {
    let home = env_path("RSCODE_HOME").unwrap_or_else(|| user_home().join(".rscode"));
    let upstream = user_home().join(".t3");
    let canonical = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    if canonical(&home).starts_with(canonical(&upstream)) {
        return Err(format!("{} is inside T3 Code's own data folder; choose another RSCODE_HOME.", home.display()));
    }
    Ok(home)
}

fn macos_languages() -> Vec<String> {
    let out = std::process::Command::new("defaults").args(["read", "-g", "AppleLanguages"]).output();
    let text = out.ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
    let langs: Vec<String> = text
        .lines()
        .map(|l| l.trim().trim_matches(|c| c == ',' || c == '"').to_owned())
        .filter(|l| !l.is_empty() && l != "(" && l != ")")
        .collect();
    if langs.is_empty() {
        let lang = std::env::var("LANG").unwrap_or_else(|_| "en-US".into());
        vec![lang.split('.').next().unwrap_or("en-US").replace('_', "-")]
    } else {
        langs
    }
}

/// Only the app's own pages may load in the window (upstream blocks
/// cross-origin navigation and sends links to the browser instead).
fn is_app_url(url: &url::Url) -> bool {
    url.scheme() == assets::SCHEME && url.host_str() == Some("localhost")
}

fn open_outside(url: &url::Url) {
    if let Some(safe) = bridge::safe_external_url(url.as_str()) {
        tauri::async_runtime::spawn(bridge::open_url(safe));
    }
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_env("RSCODE_LOG").unwrap_or_else(|_| "info".into()))
        .init();
    let spec_members = serde_json::from_str::<Vec<serde_json::Value>>(BRIDGE_SPEC).map(|s| s.len()).unwrap_or(0);
    tracing::info!(
        implemented = bridge::IMPLEMENTED_SYNC.len() + bridge::IMPLEMENTED_ASYNC.len(),
        upstream = spec_members,
        "desktopBridge members implemented in Rust"
    );

    let home = resolve_home().unwrap_or_else(|e| fatal(&e));
    let node = resolve_node().unwrap_or_else(|e| fatal(&e));
    let entry = env_path("RSCODE_SERVER_ENTRY").unwrap_or_else(|| repo_root().join("apps/server/dist/bin.mjs"));
    if !entry.is_file() {
        fatal(&format!("The server build is missing at {}. Run rust/tools/mac-setup.sh.", entry.display()));
    }
    let secret = backend::random_token();
    let node_port = backend::free_port().unwrap_or_else(|e| fatal(&format!("No free port: {e}")));

    let supervisor = Supervisor::start(
        BackendSpec {
            node,
            entry,
            bootstrap: Bootstrap {
                mode: "desktop",
                no_browser: true,
                port: node_port,
                t3_home: home.display().to_string(),
                host: "127.0.0.1".into(),
                desktop_bootstrap_token: token::current(&secret),
                desktop_bootstrap_secret: secret.clone(),
                tailscale_serve_enabled: false,
                tailscale_serve_port: 443,
                desktop_app_update: false,
            },
            extra_allowed_origins: vec![assets::ORIGIN.into()],
        },
        Duration::from_secs(120),
        alert_later,
    )
    .unwrap_or_else(|e| fatal(&format!("The local server failed to start: {e}")));

    let gateway_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap_or_else(|e| fatal(&format!("No gateway port: {e}")));
    gateway_listener.set_nonblocking(true).expect("nonblocking listener");
    let gateway_port = gateway_listener.local_addr().expect("gateway addr").port();
    let gateway = Gateway::new(
        GatewayConfig {
            upstream: format!("http://127.0.0.1:{node_port}").parse().expect("upstream uri"),
            force_node: ForceNode::parse(&std::env::var("RSCODE_FORCE_NODE").unwrap_or_default()),
        },
        gateway::native_registry(),
    )
    .expect("gateway config");
    tauri::async_runtime::spawn(async move {
        let listener = tokio::net::TcpListener::from_std(gateway_listener).expect("tokio listener");
        if let Err(e) = gateway::serve(listener, gateway).await {
            tracing::error!(%e, "gateway stopped");
        }
    });

    let snapshot = json!({
        "appBranding": { "baseName": "rscode", "stageLabel": "Dev", "displayName": "rscode (Dev)" },
        "relayTelemetryEnabled": null,
        "systemLocale": macos_languages().first().cloned(),
        "preferredSystemLanguages": macos_languages(),
        "localEnvironmentEnabled": true,
        "windowFullscreen": false,
        "localEnvironmentBootstraps": bridge::local_environment_bootstraps(gateway_port, &secret),
    });
    // Block-scoped and origin-gated: other pages never see the token or a bridge.
    let init_script = format!(
        "if (location.protocol === \"{}:\" && location.host === \"localhost\") {{\nconst __RSCODE_CONFIG__ = {{ snapshot: {snapshot}, spec: {BRIDGE_SPEC} }};\n{BRIDGE_JS}\n}}",
        assets::SCHEME
    );
    let web_root = env_path("RSCODE_WEB_DIST").unwrap_or_else(|| repo_root().join("apps/web/dist"));
    let shell = Arc::new(bridge::Shell::new(format!("http://127.0.0.1:{node_port}"), secret.clone(), home));
    let supervisor = Arc::new(supervisor);
    let exit_supervisor = supervisor.clone();

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(shell)
        .register_uri_scheme_protocol(assets::SCHEME, move |ctx, request| {
            let root = match ctx.app_handle().path().resource_dir() {
                Ok(dir) if dir.join("web/index.html").is_file() => dir.join("web"),
                _ => web_root.clone(),
            };
            assets::serve(&root, &request)
        })
        .invoke_handler(tauri::generate_handler![bridge::bridge_call])
        .setup(move |app| {
            let builder = WebviewWindowBuilder::new(app, "main", WebviewUrl::CustomProtocol(format!("{}/", assets::ORIGIN).parse()?))
                .title("rscode")
                .inner_size(1280.0, 820.0)
                .min_inner_size(720.0, 480.0)
                // Keep HTML5 drag and drop for attachments, as in Electron.
                .disable_drag_drop_handler()
                .initialization_script(&init_script)
                .on_navigation(|url| {
                    if is_app_url(url) {
                        return true;
                    }
                    open_outside(url);
                    false
                })
                .on_new_window(|url, _features| {
                    open_outside(&url);
                    NewWindowResponse::Deny
                });
            // Electron uses hiddenInset: traffic lights over the web content.
            #[cfg(target_os = "macos")]
            let builder = builder.title_bar_style(tauri::TitleBarStyle::Overlay).hidden_title(true);
            let window = builder.build()?;

            let watched = window.clone();
            let last_fullscreen = std::sync::atomic::AtomicBool::new(false);
            window.on_window_event(move |event| match event {
                tauri::WindowEvent::Resized(_) => {
                    let now = watched.is_fullscreen().unwrap_or(false);
                    if last_fullscreen.swap(now, std::sync::atomic::Ordering::Relaxed) != now {
                        let _ = watched.emit("bridge://onWindowFullscreenStateChange", now);
                    }
                }
                // macOS apps stay running when their window closes; agents keep working.
                tauri::WindowEvent::CloseRequested { api, .. } => {
                    api.prevent_close();
                    let _ = watched.hide();
                }
                // Upstream clears the dock badge when the window gains focus.
                tauri::WindowEvent::Focused(true) => {
                    let _ = watched.set_badge_count(None);
                    let _ = watched.emit("bridge://onNotificationBadgeClear", ());
                }
                _ => {}
            });

            // Bootstrap tokens rotate every 12 h; keep the page's copy current.
            let handle = app.handle().clone();
            let refresh_secret = secret.clone();
            tauri::async_runtime::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(30 * 60)).await;
                    let _ = handle.emit(
                        "bridge://rscode/localEnvironmentBootstraps",
                        bridge::local_environment_bootstraps(gateway_port, &refresh_secret),
                    );
                }
            });
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("build tauri app")
        .run(move |app, event| match event {
            #[cfg(target_os = "macos")]
            tauri::RunEvent::Reopen { has_visible_windows: false, .. } => {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.show();
                    let _ = window.set_focus();
                }
            }
            tauri::RunEvent::Exit => {
                // Stops the Node server by its captured PID.
                exit_supervisor.stop();
            }
            _ => {
                let _ = app;
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_engine_range_matches_upstream() {
        for ok in ["22.16.0", "v22.23.5", "23.11.0", "24.10.0", "26.13.1"] {
            assert!(node_version_supported(ok), "{ok}");
        }
        for bad in ["22.15.9", "23.10.0", "24.9.0", "20.18.0", ""] {
            assert!(!node_version_supported(bad), "{bad}");
        }
    }

    #[test]
    fn only_app_pages_may_load() {
        assert!(is_app_url(&"rscode://localhost/threads/1".parse().unwrap()));
        assert!(!is_app_url(&"https://evil.example/".parse().unwrap()));
        assert!(!is_app_url(&"rscode://other/".parse().unwrap()));
    }

    #[test]
    fn upstream_home_is_refused() {
        std::env::set_var("RSCODE_HOME", user_home().join(".t3/userdata"));
        assert!(resolve_home().is_err());
        std::env::set_var("RSCODE_HOME", user_home().join(".rscode-test"));
        assert!(resolve_home().is_ok());
        std::env::remove_var("RSCODE_HOME");
    }

    /// The init script must not leak the config into the page's globals.
    #[test]
    fn bridge_js_reads_config_lexically() {
        assert!(BRIDGE_JS.contains("__RSCODE_CONFIG__"));
        assert!(!BRIDGE_JS.contains("window.__RSCODE__"));
    }
}
