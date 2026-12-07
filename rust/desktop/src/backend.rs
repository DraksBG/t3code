//! Supervises the upstream Node server, started exactly as the Electron app
//! starts it: `node <server>/dist/bin.mjs --bootstrap-fd 3` with a one-line
//! JSON `DesktopBackendBootstrap` on fd 3.

use serde::Serialize;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// The subset of upstream `DesktopBackendBootstrap` the macOS shell sends.
/// Field names and optionality must match packages/contracts/src/desktopBootstrap.ts.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Bootstrap {
    pub mode: &'static str,
    pub no_browser: bool,
    pub port: u16,
    pub t3_home: String,
    pub host: String,
    pub desktop_bootstrap_token: String,
    pub tailscale_serve_enabled: bool,
    /// PortSchema rejects 0 even when Tailscale Serve is disabled.
    pub tailscale_serve_port: u16,
    pub desktop_app_update: bool,
}

pub struct BackendSpec {
    pub node: PathBuf,
    pub entry: PathBuf,
    pub bootstrap: Bootstrap,
    /// Origins the server must accept besides upstream's desktop origins.
    pub extra_allowed_origins: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum BackendError {
    #[error("could not create the bootstrap pipe: {0}")]
    Pipe(std::io::Error),
    #[error("could not start {node}: {source}")]
    Spawn { node: String, source: std::io::Error },
    #[error("server did not accept connections on port {0} within {1:?}")]
    NotReady(u16, Duration),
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
    pub fn start(spec: BackendSpec) -> Result<Self, BackendError> {
        let (read_end, write_end) = pipe().map_err(BackendError::Pipe)?;
        let read_raw = read_end.as_raw_fd();
        let mut command = Command::new(&spec.node);
        command
            .arg(&spec.entry)
            .arg("--bootstrap-fd")
            .arg(BOOTSTRAP_FD.to_string())
            .env("T3CODE_DEV_ALLOWED_ORIGINS", spec.extra_allowed_origins.join(","))
            .stdin(Stdio::null());
        // SAFETY: only async-signal-safe calls (dup2) run between fork and exec.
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
            if let Ok(Some(_)) = self.child.try_wait() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Err(BackendError::NotReady(self.port, timeout))
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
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

    #[test]
    fn bootstrap_uses_upstream_field_names() {
        let b = Bootstrap {
            mode: "desktop",
            no_browser: true,
            port: 4000,
            t3_home: "/tmp/x".into(),
            host: "127.0.0.1".into(),
            desktop_bootstrap_token: "t".into(),
            tailscale_serve_enabled: false,
            tailscale_serve_port: 443,
            desktop_app_update: false,
        };
        let v = serde_json::to_value(&b).unwrap();
        for key in ["mode", "noBrowser", "port", "t3Home", "host", "desktopBootstrapToken", "tailscaleServeEnabled", "tailscaleServePort", "desktopAppUpdate"] {
            assert!(v.get(key).is_some(), "missing {key}");
        }
    }

    #[test]
    fn bootstrap_line_reaches_fd3_of_the_child() {
        let dir = std::env::temp_dir().join(format!("rscode-fd3-{}", random_token()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("out.txt");
        // A stand-in "node" that copies fd 3 to a file, then idles like a server.
        let script = dir.join("fake-node.sh");
        std::fs::write(&script, format!("#!/bin/sh\nhead -n1 <&3 > '{}'\nsleep 30\n", out.display())).unwrap();
        std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let spec = BackendSpec {
            node: script,
            entry: PathBuf::from("ignored.mjs"),
            bootstrap: Bootstrap {
                mode: "desktop",
                no_browser: true,
                port: free_port().unwrap(),
                t3_home: dir.display().to_string(),
                host: "127.0.0.1".into(),
                desktop_bootstrap_token: "secret".into(),
                tailscale_serve_enabled: false,
                tailscale_serve_port: 443,
                desktop_app_update: false,
            },
            extra_allowed_origins: vec!["rscode://localhost".into()],
        };
        let backend = Backend::start(spec).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !out.exists() || std::fs::read_to_string(&out).unwrap().is_empty() {
            assert!(Instant::now() < deadline, "fd 3 never delivered");
            std::thread::sleep(Duration::from_millis(20));
        }
        let line: serde_json::Value = serde_json::from_str(std::fs::read_to_string(&out).unwrap().trim()).unwrap();
        assert_eq!(line["desktopBootstrapToken"], "secret");
        drop(backend);
        let _ = std::fs::remove_dir_all(dir);
    }
}
