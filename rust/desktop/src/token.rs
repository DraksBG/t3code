//! Rotating desktop bootstrap tokens, as packages/shared/src/desktopBootstrapToken.ts:
//! HMAC-SHA256(secret, "t3-desktop-bootstrap:<window>") in 12-hour windows.
//! The server accepts the previous, current and next window, so a leaked
//! token expires instead of granting access for the whole session.

use hmac::{Hmac, Mac};
use sha2::Sha256;

pub const WINDOW_MS: u64 = 12 * 60 * 60 * 1000;

pub fn derive(secret: &str, window: u64) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC takes any key length");
    mac.update(format!("t3-desktop-bootstrap:{window}").as_bytes());
    mac.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

pub fn current_at(secret: &str, now_ms: u64) -> String {
    derive(secret, now_ms / WINDOW_MS)
}

pub fn current(secret: &str) -> String {
    let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
    current_at(secret, now_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Vectors computed independently with Python's hmac module.
    #[test]
    fn matches_upstream_derivation() {
        assert_eq!(derive("s3cret", 42), "94418662a417fb711ff81e0aabe72201c24e4184642621713296bdd16f620f17");
        assert_eq!(current_at("s3cret", 1_765_100_000_000), "5853db48149c8c45ebe32dcf5428c47e4bf5b149b3e99f29c1f8cb82037b466f");
    }
}
