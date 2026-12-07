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
mod catalog;
mod theme;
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
/// Runs a command, killing it after `timeout` (a blocking ~/.zshrc must not
/// hang launch; upstream bounds its shell probe the same way).
fn output_within(mut command: std::process::Command, timeout: Duration) -> Option<String> {
    let mut child = command.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).stdin(std::process::Stdio::null()).spawn().ok()?;
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(Duration::from_millis(25)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let mut out = String::new();
    std::io::Read::read_to_string(&mut child.stdout.take()?, &mut out).ok()?;
    Some(out)
}

fn resolve_node() -> Result<PathBuf, String> {
    let node = env_path("RSCODE_NODE").or_else(|| {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
        let mut probe = std::process::Command::new(shell);
        probe.args(["-ilc", "command -v node"]);
        let out = output_within(probe, Duration::from_secs(10))?;
        // Interactive shells may print banners first; the path is the last line.
        out.lines().map(str::trim).rfind(|l| l.starts_with('/')).map(PathBuf::from)
    });
    let node = node.ok_or("Node.js was not found. Install Node 24 (for example with nvm) or set RSCODE_NODE.")?;
    let mut probe = std::process::Command::new(&node);
    probe.args(["-p", "process.versions.node"]);
    let version = output_within(probe, Duration::from_secs(10)).ok_or_else(|| format!("Could not run {}.", node.display()))?;
    let version = version.trim().to_owned();
    if !node_version_supported(&version) {
        return Err(format!("{} is Node {version}; the server needs {NODE_ENGINES}.", node.display()));
    }
    Ok(node)
}

/// Resolves symlinks and `..` through the deepest existing ancestor, so a
/// path that does not exist yet is still compared by its real location.
fn real_path(path: &Path) -> PathBuf {
    let mut existing = path.to_path_buf();
    let mut rest = Vec::new();
    while !existing.exists() {
        match (existing.file_name().map(|n| n.to_os_string()), existing.parent()) {
            (Some(name), Some(parent)) => {
                rest.push(name);
                existing = parent.to_path_buf();
            }
            _ => break,
        }
    }
    let mut real = existing.canonicalize().unwrap_or(existing);
    for part in rest.into_iter().rev() {
        if part == ".." {
            real.pop();
        } else if part != "." {
            real.push(part);
        }
    }
    real
}

fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// APFS is case-insensitive by default, so ~/.T3 is ~/.t3. A path counts as
/// inside if either its symlink-resolved or its lexical form is: refusing too
/// much is fine here, letting ~/.t3 through is not.
fn is_inside(path: &Path, dir: &Path) -> bool {
    let lower = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
    let target = lower(&real_path(dir));
    [real_path(path), real_path(&lexical(path))].iter().any(|p| lower(p).starts_with(&target))
}

/// rscode's home. Refuses upstream's: ~/.t3 is the user's live T3 Code install.
fn resolve_home() -> Result<PathBuf, String> {
    let home = env_path("RSCODE_HOME").unwrap_or_else(|| user_home().join(".rscode"));
    if is_inside(&home, &user_home().join(".t3")) {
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

fn is_app_url(url: &url::Url) -> bool {
    url.scheme() == assets::SCHEME && url.host_str() == Some("localhost")
}

/// wry asks about every navigation, iframes included, without saying which
/// frame (wkwebview/navigation.rs). Iframes legitimately load srcdoc, blob,
/// data and http(s) pages (MCP apps, previews, EPUB/font viewers), so those
/// pass here; the main frame is guarded by the link handler in bridge.js and
/// by `on_page_load`, which only fires for main-frame loads.
fn allow_navigation(url: &url::Url) -> bool {
    is_app_url(url) || matches!(url.scheme(), "about" | "blob" | "data" | "http" | "https")
}

/// A main-frame load that leaves the app: upstream blocks it (will-navigate)
/// and opens the URL in the browser; we do the same, then return to the app.
fn main_frame_escaped(url: &url::Url) -> bool {
    !is_app_url(url) && !matches!(url.scheme(), "about")
}

fn open_outside(url: &url::Url) {
    if let Some(safe) = bridge::safe_external_url(url.as_str()) {
        tauri::async_runtime::spawn(bridge::open_url(safe));
    }
}

/// Logs go to stderr and to <home>/logs/rscode.log (rewritten each launch),
/// so a Finder-launched app still leaves a trail.
fn init_logging(logs: &Path) {
    use tracing_subscriber::fmt::writer::MakeWriterExt;
    let filter = tracing_subscriber::EnvFilter::try_from_env("RSCODE_LOG").unwrap_or_else(|_| "info".into());
    match std::fs::create_dir_all(logs).and_then(|_| std::fs::File::create(logs.join("rscode.log"))) {
        Ok(file) => tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .with_writer(std::io::stderr.and(std::sync::Mutex::new(file)))
            .init(),
        Err(_) => tracing_subscriber::fmt().with_env_filter(filter).init(),
    }
}

fn main() {
    let home = resolve_home().unwrap_or_else(|e| fatal(&e));
    let logs = home.join("logs");
    init_logging(&logs);
    let spec_members = serde_json::from_str::<Vec<serde_json::Value>>(BRIDGE_SPEC).map(|s| s.len()).unwrap_or(0);
    tracing::info!(
        implemented = bridge::IMPLEMENTED_SYNC.len() + bridge::IMPLEMENTED_ASYNC.len(),
        grouped = bridge::IMPLEMENTED_GROUPED.len(),
        upstream = spec_members,
        "desktopBridge members implemented in Rust"
    );

    if let Err(e) = theme::seed(&home) {
        tracing::warn!(error = %e, "could not install the Liquid Glass theme");
    }

    let node = resolve_node().unwrap_or_else(|e| fatal(&e));
    let entry = env_path("RSCODE_SERVER_ENTRY").unwrap_or_else(|| repo_root().join("apps/server/dist/bin.mjs"));
    if !entry.is_file() {
        fatal(&format!("The server build is missing at {}. Run rust/tools/mac-setup.sh.", entry.display()));
    }
    let gateway_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap_or_else(|e| fatal(&format!("No gateway port: {e}")));
    gateway_listener.set_nonblocking(true).expect("nonblocking listener");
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
            log_file: Some(logs.join("server.log")),
        },
        Duration::from_secs(120),
        alert_later,
    )
    .unwrap_or_else(|e| fatal(&format!("The local server failed to start: {e}")));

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
    // A fresh server log per launch; the supervisor appends restarts to it.
    let _ = std::fs::write(logs.join("server.log"), b"");
    let _ = std::fs::write(logs.join("webview.log"), b"");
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
        .invoke_handler(tauri::generate_handler![bridge::bridge_call, bridge::bridge_log])
        .setup(move |app| {
            let builder = WebviewWindowBuilder::new(app, "main", WebviewUrl::CustomProtocol(format!("{}/", assets::ORIGIN).parse()?))
                .title("rscode")
                .inner_size(1280.0, 820.0)
                .min_inner_size(720.0, 480.0)
                // Keep HTML5 drag and drop for attachments, as in Electron.
                .disable_drag_drop_handler()
                .initialization_script(&init_script)
                .on_navigation(allow_navigation)
                .on_page_load(|window, payload| {
                    if payload.event() == tauri::webview::PageLoadEvent::Started && main_frame_escaped(payload.url()) {
                        open_outside(payload.url());
                        if let Ok(home) = format!("{}/", assets::ORIGIN).parse() {
                            let _ = window.navigate(home);
                        }
                    }
                })
                .on_new_window(|url, _features| {
                    open_outside(&url);
                    NewWindowResponse::Deny
                });
            // Electron uses hiddenInset: traffic lights over the web content.
            // The window is see-through with system glass behind the page; opaque themes cover it
            // exactly as before, and a theme with translucent colors shows it. Liquid Glass needs
            // macOS 26; older systems get the sidebar material.
            #[cfg(target_os = "macos")]
            let builder = builder
                .title_bar_style(tauri::TitleBarStyle::Overlay)
                .hidden_title(true)
                .transparent(true)
                .effects(
                    tauri::window::EffectsBuilder::new()
                        .effects([tauri::window::Effect::LiquidGlassRegular, tauri::window::Effect::Sidebar])
                        .state(tauri::window::EffectState::FollowsWindowActiveState)
                        .build(),
                );
            let window = builder.build()?;

            let watched = window.clone();
            let focus_secret = secret.clone();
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
                    // Timers stall while the Mac sleeps; refresh the rotating token on focus too.
                    let _ = watched.emit(
                        "bridge://rscode/localEnvironmentBootstraps",
                        bridge::local_environment_bootstraps(gateway_port, &focus_secret),
                    );
                }
                _ => {}
            });

            // SIGTERM/SIGINT (kill, Ctrl-C, the benchmark) quit cleanly so the
            // Node server is stopped instead of orphaned.
            let quit = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                use tokio::signal::unix::{signal, SignalKind};
                let (Ok(mut term), Ok(mut int)) = (signal(SignalKind::terminate()), signal(SignalKind::interrupt())) else {
                    return;
                };
                tokio::select! {
                    _ = term.recv() => {}
                    _ = int.recv() => {}
                }
                quit.exit(0);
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
    fn navigation_policy_allows_iframes_and_guards_the_main_frame() {
        let url = |s: &str| s.parse::<url::Url>().unwrap();
        // Iframe content upstream renders: srcdoc, blob, data, http(s) apps and previews.
        for ok in ["rscode://localhost/threads/1", "about:srcdoc", "about:blank", "blob:rscode://localhost/x", "data:text/html,hi", "http://127.0.0.1:5173/", "https://mcp.example/app"] {
            assert!(allow_navigation(&url(ok)), "{ok}");
        }
        for blocked in ["file:///etc/passwd", "javascript:alert(1)", "vscode://file/x"] {
            assert!(!allow_navigation(&url(blocked)), "{blocked}");
        }
        assert!(!main_frame_escaped(&url("rscode://localhost/settings")));
        assert!(!main_frame_escaped(&url("about:blank")));
        assert!(main_frame_escaped(&url("https://evil.example/")));
        assert!(main_frame_escaped(&url("rscode://other/")));
    }

    #[test]
    fn upstream_home_is_refused_however_it_is_spelled() {
        let base = std::env::temp_dir().join(format!("rscode-home-{}", std::process::id()));
        let upstream = base.join(".t3");
        std::fs::create_dir_all(upstream.join("userdata")).unwrap();
        assert!(is_inside(&upstream.join("userdata"), &upstream));
        assert!(is_inside(&upstream.join("not-created-yet/deeper"), &upstream));
        assert!(is_inside(&base.join(".T3/new"), &upstream), "APFS is case-insensitive");
        assert!(is_inside(&base.join("elsewhere/../.t3/x"), &upstream));
        std::os::unix::fs::symlink(&upstream, base.join("link")).ok();
        assert!(is_inside(&base.join("link/x"), &upstream));
        assert!(!is_inside(&base.join(".rscode"), &upstream));
        assert!(!is_inside(&base.join(".t3code"), &upstream));
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn slow_probes_are_cut_off() {
        let mut slow = std::process::Command::new("sh");
        slow.args(["-c", "sleep 5; echo late"]);
        let started = std::time::Instant::now();
        assert_eq!(output_within(slow, Duration::from_millis(200)), None);
        assert!(started.elapsed() < Duration::from_secs(2));
        let mut fast = std::process::Command::new("sh");
        fast.args(["-c", "echo /usr/bin/node"]);
        assert_eq!(output_within(fast, Duration::from_secs(5)).as_deref(), Some("/usr/bin/node\n"));
    }

    /// The init script must not leak the config into the page's globals.
    #[test]
    fn bridge_js_reads_config_lexically() {
        assert!(BRIDGE_JS.contains("__RSCODE_CONFIG__"));
        assert!(!BRIDGE_JS.contains("window.__RSCODE__"));
    }
}
