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

use backend::{Backend, BackendSpec, Bootstrap};
use gateway::{ForceNode, Gateway, GatewayConfig, Registry};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tauri::{Emitter, Manager, WebviewUrl, WebviewWindowBuilder};

const BRIDGE_JS: &str = include_str!("../bridge.js");
const BRIDGE_SPEC: &str = include_str!("../bridge-spec.json");

/// Dev builds run against the checkout; env vars override for packaging and tests.
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).map(PathBuf::from)
}

/// Apps opened from Finder get launchd's minimal PATH, so nvm/homebrew `node`
/// is only found through the user's login shell.
fn resolve_node() -> PathBuf {
    if let Some(p) = env_path("RSCODE_NODE") {
        return p;
    }
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
    std::process::Command::new(shell)
        .args(["-lc", "command -v node"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("node"))
}

fn state_dir() -> PathBuf {
    env_path("RSCODE_HOME").unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into())).join(".rscode"))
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
    let home = state_dir();
    let node = resolve_node();
    let entry = env_path("RSCODE_SERVER_ENTRY").unwrap_or_else(|| repo_root().join("apps/server/dist/bin.mjs"));
    let token = backend::random_token();
    let node_port = backend::free_port().expect("free port for the Node server");

    let mut node_backend = Backend::start(BackendSpec {
        node,
        entry,
        bootstrap: Bootstrap {
            mode: "desktop",
            no_browser: true,
            port: node_port,
            t3_home: home.display().to_string(),
            host: "127.0.0.1".into(),
            desktop_bootstrap_token: token.clone(),
            tailscale_serve_enabled: false,
            tailscale_serve_port: 443,
            desktop_app_update: false,
        },
        extra_allowed_origins: vec![assets::ORIGIN.into()],
    })
    .expect("start the Node server");
    node_backend.wait_until_listening(Duration::from_secs(60)).expect("Node server listening");
    tracing::info!(pid = node_backend.pid(), port = node_port, "node server ready");

    let gateway_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("gateway port");
    gateway_listener.set_nonblocking(true).expect("nonblocking listener");
    let gateway_port = gateway_listener.local_addr().expect("gateway addr").port();
    let gateway = Gateway::new(
        GatewayConfig {
            upstream: format!("http://127.0.0.1:{node_port}").parse().expect("upstream uri"),
            force_node: ForceNode::parse(&std::env::var("RSCODE_FORCE_NODE").unwrap_or_default()),
        },
        Registry::new(),
    )
    .expect("gateway config");
    tauri::async_runtime::spawn(async move {
        let listener = tokio::net::TcpListener::from_std(gateway_listener).expect("tokio listener");
        if let Err(e) = axum_serve(listener, gateway).await {
            tracing::error!(%e, "gateway stopped");
        }
    });

    let http_base = format!("http://127.0.0.1:{gateway_port}/");
    let snapshot = json!({
        "appBranding": { "baseName": "rscode", "stageLabel": "Dev", "displayName": "rscode (Dev)" },
        "relayTelemetryEnabled": null,
        "systemLocale": macos_languages().first().cloned(),
        "preferredSystemLanguages": macos_languages(),
        "localEnvironmentEnabled": true,
        "windowFullscreen": false,
        "localEnvironmentBootstraps": [{
            "id": "primary",
            "label": "Local environment",
            "runningDistro": null,
            "httpBaseUrl": http_base,
            "wsBaseUrl": format!("ws://127.0.0.1:{gateway_port}/"),
            "bootstrapToken": token,
        }],
    });
    let init_script = format!("window.__RSCODE__ = {{ snapshot: {snapshot}, spec: {BRIDGE_SPEC} }};\n{BRIDGE_JS}");
    let web_root = env_path("RSCODE_WEB_DIST").unwrap_or_else(|| repo_root().join("apps/web/dist"));
    let shell = Arc::new(bridge::Shell::new(format!("http://127.0.0.1:{node_port}"), token, home));

    let node_backend = std::sync::Mutex::new(Some(node_backend));
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(shell)
        .register_uri_scheme_protocol(assets::SCHEME, move |_ctx, request| {
            let root = match _ctx.app_handle().path().resource_dir() {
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
                .initialization_script(&init_script);
            // Electron uses hiddenInset: traffic lights over the web content.
            #[cfg(target_os = "macos")]
            let builder = builder.title_bar_style(tauri::TitleBarStyle::Overlay).hidden_title(true);
            let window = builder.build()?;
            let watched = window.clone();
            let last_fullscreen = std::sync::atomic::AtomicBool::new(false);
            window.on_window_event(move |event| {
                if let tauri::WindowEvent::Resized(_) = event {
                    let now = watched.is_fullscreen().unwrap_or(false);
                    if last_fullscreen.swap(now, std::sync::atomic::Ordering::Relaxed) != now {
                        let _ = watched.emit("bridge://onWindowFullscreenStateChange", now);
                    }
                }
            });
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("build tauri app")
        .run(move |_app, event| {
            if let tauri::RunEvent::Exit = event {
                // Dropping the handle stops the Node server by its captured PID.
                node_backend.lock().expect("backend lock").take();
            }
        });
}

async fn axum_serve(listener: tokio::net::TcpListener, gateway: Gateway) -> std::io::Result<()> {
    gateway::serve(listener, gateway).await
}
