//! Exchanges the desktop bootstrap token for a bearer token, as
//! `bootstrapRemoteBearerSession` in packages/client-runtime does:
//! an RFC 8693 token exchange, form-encoded, POST /oauth/token.

use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use serde::Deserialize;
use std::time::{Duration, Instant};

const GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:token-exchange";
const BOOTSTRAP_TOKEN_TYPE: &str = "urn:t3:params:oauth:token-type:environment-bootstrap";
const ACCESS_TOKEN_TYPE: &str = "urn:ietf:params:oauth:token-type:access_token";

#[derive(Debug, Deserialize)]
struct AccessTokenResult {
    access_token: String,
    expires_in: f64,
}

/// A bearer token and when to stop reusing it.
#[derive(Debug, Clone)]
pub struct BearerToken {
    pub token: String,
    pub refresh_after: std::time::Instant,
}

const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(10);

pub fn token_request_body(credential: &str) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", GRANT_TYPE)
        .append_pair("subject_token", credential)
        .append_pair("subject_token_type", BOOTSTRAP_TOKEN_TYPE)
        .append_pair("requested_token_type", ACCESS_TOKEN_TYPE)
        .append_pair("client_label", "rscode Desktop")
        .append_pair("client_device_type", "desktop")
        .append_pair("client_os", "macOS")
        .finish()
}

/// Retries transient failures (server still starting) for up to `timeout`;
/// each attempt is bounded so a hung server cannot hold callers forever.
pub async fn exchange(http_base_url: &str, credential: &str, timeout: Duration) -> Result<BearerToken, String> {
    let client: Client<_, Full<Bytes>> = Client::builder(TokioExecutor::new()).build_http();
    let url = format!("{}/oauth/token", http_base_url.trim_end_matches('/'));
    let deadline = Instant::now() + timeout;
    loop {
        let request = hyper::Request::post(&url)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Full::new(Bytes::from(token_request_body(credential))))
            .map_err(|e| e.to_string())?;
        let attempt = async {
            let response = client.request(request).await.map_err(|e| (false, e.to_string()))?;
            let status = response.status();
            let body = response.into_body().collect().await.map_err(|e| (false, e.to_string()))?.to_bytes();
            if status.is_success() {
                let parsed: AccessTokenResult = serde_json::from_slice(&body).map_err(|e| (true, e.to_string()))?;
                // Refresh at half-life so a token never expires mid-use.
                let half = if parsed.expires_in.is_finite() { (parsed.expires_in / 2.0).clamp(0.0, 86_400.0) } else { 0.0 };
                let lifetime = Duration::from_secs_f64(half);
                return Ok(BearerToken { token: parsed.access_token, refresh_after: Instant::now() + lifetime });
            }
            let fatal = status.is_client_error();
            Err((fatal, format!("token exchange failed ({status}): {}", String::from_utf8_lossy(&body))))
        };
        let error = match tokio::time::timeout(ATTEMPT_TIMEOUT, attempt).await {
            Ok(Ok(token)) => return Ok(token),
            Ok(Err((true, message))) => return Err(message),
            Ok(Err((false, message))) => message,
            Err(_) => format!("token exchange timed out after {ATTEMPT_TIMEOUT:?}"),
        };
        if Instant::now() >= deadline {
            return Err(error);
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_is_the_upstream_token_exchange() {
        let body = token_request_body("abc");
        let pairs: Vec<(String, String)> = url::form_urlencoded::parse(body.as_bytes()).into_owned().collect();
        assert!(pairs.contains(&("grant_type".into(), GRANT_TYPE.into())));
        assert!(pairs.contains(&("subject_token".into(), "abc".into())));
        assert!(pairs.contains(&("subject_token_type".into(), BOOTSTRAP_TOKEN_TYPE.into())));
        assert!(pairs.contains(&("requested_token_type".into(), ACCESS_TOKEN_TYPE.into())));
        assert!(pairs.contains(&("client_device_type".into(), "desktop".into())));
    }
}
