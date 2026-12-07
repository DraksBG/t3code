//! Serves the upstream web build on the `rscode://localhost/` scheme the way
//! apps/desktop/src/electron/ElectronProtocol.ts serves it on `t3code://app/`:
//! same SPA fallback rules and the same Content-Security-Policy.

use std::path::{Component, Path, PathBuf};
use tauri::http::{header, Request, Response, StatusCode};

pub const SCHEME: &str = "rscode";
pub const ORIGIN: &str = "rscode://localhost";

pub fn content_security_policy() -> String {
    let script = ["'self'", "'unsafe-inline'", "'wasm-unsafe-eval'", "https://challenges.cloudflare.com"];
    // ipc: and http://ipc.localhost carry Tauri's own IPC.
    let connect = ["'self'", "blob:", "http:", "https:", "ws:", "wss:", "ipc:", "http://ipc.localhost"];
    [
        "default-src 'self'".to_owned(),
        format!("script-src {}", script.join(" ")),
        format!("connect-src {}", connect.join(" ")),
        format!("img-src 'self' {SCHEME}: blob: data: http: https:"),
        format!("media-src 'self' {SCHEME}: blob: http: https:"),
        "style-src 'self' 'unsafe-inline'".to_owned(),
        format!("font-src 'self' {SCHEME}: data:"),
        "worker-src 'self' blob:".to_owned(),
        "frame-src 'self' blob: http: https:".to_owned(),
        "object-src 'self' blob: http: https:".to_owned(),
        "form-action 'self'".to_owned(),
    ]
    .join("; ")
}

/// Maps a request path inside `root`, refusing anything that escapes it.
fn resolve(root: &Path, request_path: &str) -> Option<PathBuf> {
    let decoded = percent_encoding::percent_decode_str(request_path.trim_start_matches('/')).decode_utf8().ok()?;
    let relative = Path::new(decoded.as_ref());
    if relative.components().any(|c| !matches!(c, Component::Normal(_))) {
        return None;
    }
    Some(root.join(relative))
}

pub fn serve(root: &Path, request: &Request<Vec<u8>>) -> Response<Vec<u8>> {
    let csp = content_security_policy();
    let respond = |status: StatusCode, mime: &str, body: Vec<u8>| {
        Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, mime)
            .header("Content-Security-Policy", &csp)
            .body(body)
            .expect("static response parts")
    };
    if !matches!(*request.method(), tauri::http::Method::GET | tauri::http::Method::HEAD) {
        return respond(StatusCode::METHOD_NOT_ALLOWED, "text/plain", Vec::new());
    }
    let path = request.uri().path();
    let Some(asset) = resolve(root, path) else {
        return respond(StatusCode::NOT_FOUND, "text/plain", Vec::new());
    };
    // Only app routes fall back to index.html; bundled chunks 404 when missing.
    let accepts_html = request
        .headers()
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("text/html"));
    let may_fallback = asset.extension().is_none() || accepts_html;
    let file = if may_fallback && !asset.is_file() { root.join("index.html") } else { asset };
    match std::fs::read(&file) {
        Ok(bytes) => {
            let mime = mime_guess::from_path(&file).first_or_octet_stream();
            let body = if request.method() == tauri::http::Method::HEAD { Vec::new() } else { bytes };
            respond(StatusCode::OK, mime.as_ref(), body)
        }
        Err(_) => respond(StatusCode::NOT_FOUND, "text/plain", Vec::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each test gets its own directory: tests run in parallel.
    fn site(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rscode-assets-{}-{name}", std::process::id()));
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::write(dir.join("index.html"), "<html>app</html>").unwrap();
        std::fs::write(dir.join("assets/app.js"), "console.log(1)").unwrap();
        dir
    }

    fn get(root: &Path, path: &str, accept: &str) -> Response<Vec<u8>> {
        let req = Request::builder().uri(format!("{ORIGIN}{path}")).header("accept", accept).body(Vec::new()).unwrap();
        serve(root, &req)
    }

    #[test]
    fn serves_files_with_mime_and_csp() {
        let root = site("mime");
        let r = get(&root, "/assets/app.js", "*/*");
        assert_eq!(r.status(), 200);
        assert!(r.headers()["content-type"].to_str().unwrap().contains("javascript"));
        assert!(r.headers()["content-security-policy"].to_str().unwrap().contains("connect-src 'self' blob: http: https: ws: wss:"));
    }

    #[test]
    fn app_routes_fall_back_to_index_but_chunks_do_not() {
        let root = site("fallback");
        assert_eq!(get(&root, "/settings/general", "text/html").body(), b"<html>app</html>");
        assert_eq!(get(&root, "/threads/abc", "*/*").body(), b"<html>app</html>");
        assert_eq!(get(&root, "/assets/missing.js", "*/*").status(), 404);
    }

    #[test]
    fn path_traversal_is_refused() {
        let root = site("traversal");
        assert_eq!(get(&root, "/../etc/passwd", "*/*").status(), 404);
        assert_eq!(get(&root, "/%2e%2e/etc/passwd", "*/*").status(), 404);
    }
}
