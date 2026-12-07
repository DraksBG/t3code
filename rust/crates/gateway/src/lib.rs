//! rscode gateway: the backend's front door.
//!
//! Every HTTP request and WebSocket frame goes to the upstream Node server
//! unchanged, except RPC requests for methods registered as native, which run
//! in Rust. Moving a method to Rust is therefore invisible to the web client.

mod native;
mod ws;

pub use native::{native_registry, ForceNode, NativeMethod, Registry, ResponseSink, BYTE_WINDOWED_STREAMS, COUNT_WINDOWED_STREAMS};

use axum::body::Body;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{FromRequestParts, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Request, Response, StatusCode, Uri};
use axum::Router;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use std::sync::Arc;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

#[derive(Debug, Clone)]
pub struct GatewayConfig {
    /// Base URL of the upstream Node server, e.g. `http://127.0.0.1:3773`.
    pub upstream: Uri,
    pub force_node: ForceNode,
}

#[derive(Clone)]
pub struct Gateway {
    inner: Arc<Inner>,
}

struct Inner {
    upstream_authority: String,
    registry: Registry,
    force_node: ForceNode,
    http: Client<HttpConnector, Body>,
}

#[derive(Debug, thiserror::Error)]
pub enum GatewayError {
    #[error("upstream must be an http:// URL with a host, got {0}")]
    BadUpstream(String),
}


impl Gateway {
    pub fn new(config: GatewayConfig, registry: Registry) -> Result<Self, GatewayError> {
        let upstream = &config.upstream;
        let authority = upstream
            .authority()
            .filter(|_| upstream.scheme_str() == Some("http"))
            .ok_or_else(|| GatewayError::BadUpstream(upstream.to_string()))?
            .to_string();
        Ok(Self {
            inner: Arc::new(Inner {
                upstream_authority: authority,
                registry,
                force_node: config.force_node,
                http: Client::builder(TokioExecutor::new()).build_http(),
            }),
        })
    }

    pub fn router(self) -> Router {
        Router::new().fallback(entry).with_state(self)
    }
}

pub async fn serve(listener: tokio::net::TcpListener, gateway: Gateway) -> std::io::Result<()> {
    axum::serve(listener, gateway.router()).await
}

const HOP_BY_HOP: [&str; 8] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

fn is_websocket_upgrade(headers: &HeaderMap) -> bool {
    headers
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
}

/// Path only: query strings carry wsTicket and other secrets.
fn log_path(uri: &Uri) -> &str {
    uri.path()
}

fn path_and_query(uri: &Uri) -> &str {
    uri.path_and_query().map_or("/", |pq| pq.as_str())
}

/// The client's negotiated `ackWindow` query parameter, parsed as upstream's
/// `parseSocketAckWindow`: digits only, clamped to 1..=MAX_SOCKET_ACK_WINDOW (4).
pub fn socket_ack_window(uri: &Uri) -> usize {
    uri.query()
        .into_iter()
        .flat_map(|q| q.split('&'))
        .find_map(|pair| pair.strip_prefix("ackWindow="))
        .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|v| v.parse::<usize>().ok().or(Some(usize::MAX)))
        .map_or(1, |n| n.clamp(1, 4))
}

async fn entry(State(gateway): State<Gateway>, request: Request<Body>) -> Response<Body> {
    if is_websocket_upgrade(request.headers()) {
        websocket(gateway, request).await
    } else {
        http(gateway, request).await
    }
}

fn bad_gateway(reason: impl std::fmt::Display) -> Response<Body> {
    tracing::warn!(%reason, "upstream unavailable");
    Response::builder()
        .status(StatusCode::BAD_GATEWAY)
        .body(Body::from(format!("rscode gateway: upstream unavailable: {reason}")))
        .expect("static response")
}

async fn http(gateway: Gateway, request: Request<Body>) -> Response<Body> {
    let (mut parts, body) = request.into_parts();
    let target = format!("http://{}{}", gateway.inner.upstream_authority, path_and_query(&parts.uri));
    parts.uri = match target.parse() {
        Ok(uri) => uri,
        Err(e) => return bad_gateway(e),
    };
    for name in HOP_BY_HOP {
        parts.headers.remove(name);
    }
    let (method, path) = (parts.method.clone(), log_path(&parts.uri).to_owned());
    match gateway.inner.http.request(Request::from_parts(parts, body)).await {
        Ok(response) => {
            let (mut parts, body) = response.into_parts();
            if parts.status.is_client_error() || parts.status.is_server_error() {
                tracing::info!(%method, %path, status = parts.status.as_u16(), "http");
            } else {
                tracing::debug!(%method, %path, status = parts.status.as_u16(), "http");
            }
            for name in HOP_BY_HOP {
                parts.headers.remove(name);
            }
            Response::from_parts(parts, Body::new(body))
        }
        Err(e) => bad_gateway(e),
    }
}

/// Headers the WebSocket handshake owns; everything else (auth, cookies,
/// origin, subprotocols) is passed to the upstream so it decides as upstream would.
const WS_HANDSHAKE: [&str; 6] = [
    "host",
    "connection",
    "upgrade",
    "sec-websocket-key",
    "sec-websocket-version",
    "sec-websocket-extensions",
];

async fn websocket(gateway: Gateway, request: Request<Body>) -> Response<Body> {
    let (mut parts, _body) = request.into_parts();
    let url = format!("ws://{}{}", gateway.inner.upstream_authority, path_and_query(&parts.uri));
    let mut upstream_request = match url.into_client_request() {
        Ok(r) => r,
        Err(e) => return bad_gateway(e),
    };
    for (name, value) in parts.headers.iter() {
        if !WS_HANDSHAKE.contains(&name.as_str()) {
            upstream_request.headers_mut().append(name.clone(), value.clone());
        }
    }
    let path = log_path(&parts.uri).to_owned();
    let (upstream, upstream_response) = match tokio_tungstenite::connect_async(upstream_request).await {
        Ok(pair) => {
            tracing::info!(%path, "websocket connected upstream");
            pair
        }
        Err(tokio_tungstenite::tungstenite::Error::Http(refused)) => {
            tracing::info!(%path, status = refused.status().as_u16(), "websocket refused by upstream");
            // Upstream refused the handshake (bad token, origin...): relay its answer.
            let (p, body) = refused.into_parts();
            let mut response = Response::new(Body::from(body.unwrap_or_default()));
            *response.status_mut() = p.status;
            *response.headers_mut() = p.headers;
            for name in HOP_BY_HOP {
                response.headers_mut().remove(name);
            }
            return response;
        }
        Err(e) => return bad_gateway(e),
    };
    let protocol = upstream_response
        .headers()
        .get(header::SEC_WEBSOCKET_PROTOCOL)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let upgrade = match WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
        Ok(u) => u,
        Err(rejection) => return axum::response::IntoResponse::into_response(rejection),
    };
    let upgrade = match protocol {
        Some(p) => upgrade.protocols([p]),
        None => upgrade,
    };
    let ack_window = socket_ack_window(&parts.uri);
    let mut response = upgrade.on_upgrade(move |client| ws::pump(gateway, client, upstream, ack_window));
    response.headers_mut().insert(HeaderName::from_static("x-rscode-gateway"), HeaderValue::from_static("1"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ack_window_parses_like_upstream() {
        let w = |q: &str| socket_ack_window(&format!("/ws{q}").parse().unwrap());
        assert_eq!(w(""), 1);
        assert_eq!(w("?ackWindow=4&frameParts=1"), 4);
        assert_eq!(w("?frameParts=1&ackWindow=2"), 2);
        assert_eq!(w("?ackWindow=99"), 4);
        assert_eq!(w("?ackWindow=0"), 1);
        assert_eq!(w("?ackWindow=-3"), 1);
        assert_eq!(w("?ackWindow=4x"), 1);
        assert_eq!(w("?ackWindow=99999999999999999999999"), 4);
    }
}
