//! Supervises the upstream Node server, started exactly as the Electron app
//! starts it: `node <server>/dist/bin.mjs --bootstrap-fd 3` with a one-line
//! JSON `DesktopBackendBootstrap` on fd 3, and restarted if it dies.

use serde::Serialize;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The subset of upstream `DesktopBackendBootstrap` the macOS shell sends.
/// Field names and optionality must match packages/contracts/src/desktopBootstrap.ts.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Bootstrap {
    pub mode: &'static str,
    pub no_browser: bool,
    pub port: u16,
    pub t3_home: String,
    pub host: String,
    /// The current window's token; the server derives later ones from the secret.
    pub desktop_bootstrap_token: String,
    pub desktop_bootstrap_secret: String,
    pub tailscale_serve_enabled: bool,
    /// PortSchema rejects 0 even when Tailscale Serve is disabled.
    pub tailscale_serve_port: u16,
    pub desktop_app_update: bool,
}

#[derive(Debug, Clone)]
pub struct BackendSpec {
    pub node: PathBuf,
    pub entry: PathBuf,
    pub bootstrap: Bootstrap,
    /// Origins the server must accept besides upstream's desktop origins.
    pub extra_allowed_origins: Vec<String>,
    /// Where the server's stdout/stderr go (appended); inherited when None.
    pub log_file: Option<PathBuf>,
}

/// Inherited variables that would override the bootstrap. Upstream clears the
/// same list (DESKTOP_BACKEND_ENV_NAMES); T3CODE_HOME and VITE_DEV_SERVER_URL
/// are added because rscode must never share upstream's home or dev mode.
pub const SCRUBBED_ENV: &[&str] = &[
    "T3CODE_PORT",
    "T3CODE_MODE",
    "T3CODE_NO_BROWSER",
    "T3CODE_HOST",
    "T3CODE_DESKTOP_WS_URL",
    "T3CODE_DESKTOP_LAN_HOST",
    "T3CODE_DESKTOP_HTTPS_ENDPOINTS",
    "T3CODE_TAILSCALE_SERVE",
    "T3CODE_TAILSCALE_SERVE_PORT",
    "T3CODE_HOME",
    "VITE_DEV_SERVER_URL",
];

#[derive(Debug, thiserror::Error)]
pub enum BackendError {
    #[error("could not create the bootstrap pipe: {0}")]
    Pipe(std::io::Error),
    #[error("could not start {node}: {source}")]
    Spawn { node: String, source: std::io::Error },
    #[error("the server did not accept connections on port {0} within {1:?}")]
    NotReady(u16, Duration),
    #[error("the server exited during startup ({0})")]
    Exited(String),
}

pub struct Backend {
    child: Child,
    pub port: u16,
}

const BOOTSTRAP_FD: i32 = 3;

fn pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: fds is a valid two-element buffer for pipe(2).
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    for fd in fds {
        // Neither end may leak into the child; fd 3 is created explicitly in pre_exec.
        // SAFETY: fd is a descriptor we just created.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    // SAFETY: pipe(2) returned two fresh descriptors owned by nobody else.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

impl Backend {
    pub fn start(spec: &BackendSpec) -> Result<Self, BackendError> {
        let (read_end, write_end) = pipe().map_err(BackendError::Pipe)?;
        let read_raw = read_end.as_raw_fd();
        let mut command = Command::new(&spec.node);
        command
            .arg(&spec.entry)
            .arg("--bootstrap-fd")
            .arg(BOOTSTRAP_FD.to_string())
            .env("T3CODE_DEV_ALLOWED_ORIGINS", spec.extra_allowed_origins.join(","))
            .stdin(Stdio::null());
        if let Some(path) = &spec.log_file {
            if let Ok(file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
                if let Ok(err) = file.try_clone() {
                    command.stdout(Stdio::from(file)).stderr(Stdio::from(err));
                }
            }
        }
        for name in SCRUBBED_ENV {
            command.env_remove(name);
        }
        // SAFETY: only async-signal-safe calls (dup2, fcntl) run between fork and exec.
        unsafe {
            command.pre_exec(move || {
                // dup2 onto itself keeps FD_CLOEXEC, so clear it explicitly in that case.
                let ok = if read_raw == BOOTSTRAP_FD {
                    libc::fcntl(BOOTSTRAP_FD, libc::F_SETFD, 0) == 0
                } else {
                    libc::dup2(read_raw, BOOTSTRAP_FD) >= 0
                };
                if ok {
                    Ok(())
                } else {
                    Err(std::io::Error::last_os_error())
                }
            });
        }
        let child = command
            .spawn()
            .map_err(|source| BackendError::Spawn { node: spec.node.display().to_string(), source })?;
        drop(read_end);
        let mut writer = std::fs::File::from(write_end);
        let line = serde_json::to_string(&spec.bootstrap).expect("bootstrap serializes");
        // The server reads one line, then the pipe closes.
        let _ = writeln!(writer, "{line}");
        drop(writer);
        Ok(Self { child, port: spec.bootstrap.port })
    }

    pub fn wait_until_listening(&mut self, timeout: Duration) -> Result<(), BackendError> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if std::net::TcpStream::connect(("127.0.0.1", self.port)).is_ok() {
                return Ok(());
            }
            if let Ok(Some(status)) = self.child.try_wait() {
                return Err(BackendError::Exited(status.to_string()));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Err(BackendError::NotReady(self.port, timeout))
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    fn exited(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_)))
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        // Only the PID captured at spawn is signalled; never kill by name.
        // SAFETY: plain kill(2) on our own child's PID.
        unsafe {
            libc::kill(self.child.id() as i32, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Keeps the Node server running: restarts it on the same port and secret
/// when it dies, so the web client's normal reconnect picks it up again.
pub struct Supervisor {
    current: Arc<Mutex<Option<Backend>>>,
    stopping: Arc<AtomicBool>,
}

/// Restarts allowed within RESTART_WINDOW before giving up.
const MAX_RESTARTS: usize = 5;
const RESTART_WINDOW: Duration = Duration::from_secs(300);

impl Supervisor {
    pub fn start(spec: BackendSpec, ready_timeout: Duration, on_give_up: impl Fn(String) + Send + 'static) -> Result<Self, BackendError> {
        let mut first = Backend::start(&spec)?;
        first.wait_until_listening(ready_timeout)?;
        tracing::info!(pid = first.pid(), port = first.port, "node server ready");
        let current = Arc::new(Mutex::new(Some(first)));
        let stopping = Arc::new(AtomicBool::new(false));
        let (watch_current, watch_stopping) = (current.clone(), stopping.clone());
        std::thread::spawn(move || {
            let mut restarts: Vec<Instant> = Vec::new();
            loop {
                std::thread::sleep(Duration::from_millis(500));
                if watch_stopping.load(Ordering::SeqCst) {
                    return;
                }
                // Hold the lock only to look; never across a restart, or quitting
                // during one would wait for it.
                let died = {
                    let mut guard = watch_current.lock().expect("backend lock");
                    if guard.as_mut().is_some_and(Backend::exited) {
                        guard.take();
                        true
                    } else {
                        false
                    }
                };
                if !died {
                    continue;
                }
                restarts.retain(|t| t.elapsed() < RESTART_WINDOW);
                if restarts.len() >= MAX_RESTARTS {
                    on_give_up(format!("The server stopped {MAX_RESTARTS} times in {} minutes.", RESTART_WINDOW.as_secs() / 60));
                    return;
                }
                restarts.push(Instant::now());
                tracing::warn!(attempt = restarts.len(), "node server exited; restarting");
                std::thread::sleep(Duration::from_millis(500 * restarts.len() as u64));
                if watch_stopping.load(Ordering::SeqCst) {
                    return;
                }
                let restarted = Backend::start(&spec).and_then(|mut b| b.wait_until_listening(ready_timeout).map(|_| b));
                match restarted {
                    Ok(backend) => {
                        let mut guard = watch_current.lock().expect("backend lock");
                        if watch_stopping.load(Ordering::SeqCst) {
                            drop(guard);
                            drop(backend); // quit arrived mid-restart: stop it again
                            return;
                        }
                        *guard = Some(backend);
                    }
                    Err(e) => {
                        tracing::error!(%e, "restart failed");
                        on_give_up("The server could not be restarted.".to_owned());
                        return;
                    }
                }
            }
        });
        Ok(Self { current, stopping })
    }

    pub fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        self.current.lock().expect("backend lock").take();
    }
}

/// Picks a free loopback port by binding and releasing it.
pub fn free_port() -> std::io::Result<u16> {
    Ok(std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?.port())
}

pub fn random_token() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("OS random source");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bootstrap(port: u16, home: &std::path::Path) -> Bootstrap {
        Bootstrap {
            mode: "desktop",
            no_browser: true,
            port,
            t3_home: home.display().to_string(),
            host: "127.0.0.1".into(),
            desktop_bootstrap_token: "token".into(),
            desktop_bootstrap_secret: "secret".into(),
            tailscale_serve_enabled: false,
            tailscale_serve_port: 443,
            desktop_app_update: false,
        }
    }

    #[test]
    fn bootstrap_uses_upstream_field_names() {
        let v = serde_json::to_value(bootstrap(4000, std::path::Path::new("/tmp/x"))).unwrap();
        for key in [
            "mode", "noBrowser", "port", "t3Home", "host", "desktopBootstrapToken", "desktopBootstrapSecret",
            "tailscaleServeEnabled", "tailscaleServePort", "desktopAppUpdate",
        ] {
            assert!(v.get(key).is_some(), "missing {key}");
        }
    }

    /// A stand-in "node" that records fd 3 and its environment, then idles.
    fn fake_node(dir: &std::path::Path) -> PathBuf {
        let script = dir.join("fake-node.sh");
        let out = dir.join("out.txt");
        let env = dir.join("env.txt");
        std::fs::write(&script, format!("#!/bin/sh\nenv > '{}'\nhead -n1 <&3 > '{}'\nsleep 30\n", env.display(), out.display())).unwrap();
        std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        script
    }

    fn wait_for(path: &std::path::Path) -> String {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(text) = std::fs::read_to_string(path) {
                if !text.is_empty() {
                    return text;
                }
            }
            assert!(Instant::now() < deadline, "{} never written", path.display());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn bootstrap_reaches_fd3_and_overriding_env_is_scrubbed() {
        let dir = std::env::temp_dir().join(format!("rscode-fd3-{}", random_token()));
        std::fs::create_dir_all(&dir).unwrap();
        // Set in this process; the child must not inherit them.
        std::env::set_var("T3CODE_HOME", "/Users/someone/.t3");
        std::env::set_var("T3CODE_PORT", "1");
        let spec = BackendSpec {
            node: fake_node(&dir),
            entry: PathBuf::from("ignored.mjs"),
            bootstrap: bootstrap(free_port().unwrap(), &dir),
            extra_allowed_origins: vec!["rscode://localhost".into()],
            log_file: None,
        };
        let backend = Backend::start(&spec).unwrap();
        let line: serde_json::Value = serde_json::from_str(wait_for(&dir.join("out.txt")).trim()).unwrap();
        assert_eq!(line["desktopBootstrapSecret"], "secret");
        let env = wait_for(&dir.join("env.txt"));
        for name in SCRUBBED_ENV {
            assert!(!env.lines().any(|l| l.starts_with(&format!("{name}="))), "{name} leaked into the server");
        }
        assert!(env.contains("T3CODE_DEV_ALLOWED_ORIGINS=rscode://localhost"));
        drop(backend);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A stand-in server: reads its port from the fd-3 bootstrap, listens, and
    /// exits after `life` seconds; each start appends a line to `starts`.
    fn fake_server(dir: &std::path::Path, life: &str) -> Option<PathBuf> {
        if std::process::Command::new("python3").arg("--version").output().is_err() {
            return None;
        }
        let script = dir.join("fake-server.py");
        let starts = dir.join("starts.txt");
        std::fs::write(
            &script,
            format!(
                "#!/usr/bin/env python3\nimport json, os, socket, time\nport = json.loads(os.fdopen(3).readline())['port']\nopen({starts:?}, 'a').write('start\\n')\ns = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)\ns.bind(('127.0.0.1', port)); s.listen()\nn = len(open({starts:?}).readlines())\ntime.sleep({life} if n == 1 else 30)\n",
                starts = starts.display().to_string(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        Some(script)
    }

    #[test]
    fn supervisor_restarts_a_crashed_server_and_stops_promptly() {
        let dir = std::env::temp_dir().join(format!("rscode-sup-{}", random_token()));
        std::fs::create_dir_all(&dir).unwrap();
        let Some(node) = fake_server(&dir, "1") else { return };
        let spec = BackendSpec { node, entry: dir.join("unused"), bootstrap: bootstrap(free_port().unwrap(), &dir), extra_allowed_origins: vec![], log_file: None };
        let gave_up = Arc::new(AtomicBool::new(false));
        let flag = gave_up.clone();
        let supervisor = Supervisor::start(spec, Duration::from_secs(10), move |_| flag.store(true, Ordering::SeqCst)).unwrap();
        let starts = dir.join("starts.txt");
        let deadline = Instant::now() + Duration::from_secs(10);
        while std::fs::read_to_string(&starts).map_or(0, |s| s.lines().count()) < 2 {
            assert!(Instant::now() < deadline, "no restart after the crash");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!gave_up.load(Ordering::SeqCst));
        let stopping = Instant::now();
        supervisor.stop();
        assert!(stopping.elapsed() < Duration::from_secs(6), "stop must not wait on the watcher");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn startup_exit_is_reported_not_waited_out() {
        let dir = std::env::temp_dir().join(format!("rscode-exit-{}", random_token()));
        std::fs::create_dir_all(&dir).unwrap();
        let spec = BackendSpec {
            node: PathBuf::from("/usr/bin/false"),
            entry: PathBuf::from("ignored.mjs"),
            bootstrap: bootstrap(free_port().unwrap(), &dir),
            extra_allowed_origins: vec![],
            log_file: None,
        };
        let mut backend = Backend::start(&spec).unwrap();
        let started = Instant::now();
        assert!(matches!(backend.wait_until_listening(Duration::from_secs(30)), Err(BackendError::Exited(_))));
        assert!(started.elapsed() < Duration::from_secs(5));
        let _ = std::fs::remove_dir_all(dir);
    }
}
