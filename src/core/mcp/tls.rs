//! Persistent TLS identity for the MCP server's public (LAN) mode.
//!
//! A fresh self-signed certificate per start would leave clients nothing to
//! pin, so anyone on the LAN could intercept the bearer token with their own
//! certificate. Instead one identity is generated once and reused: the private
//! key is stored like the bearer token (Secret Service, plaintext-setting
//! fallback), the public certificate as a normal setting. The settings page
//! shows the certificate's SHA-256 fingerprint so a client can be pinned to it.

use anyhow::Result;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;

use crate::core::db::Library;
use crate::core::sync::crypto::{self, ServerIdentity};

/// Setting holding the public certificate (base64 DER) — not secret.
const CERT_SETTING: &str = "mcp_tls_cert";
/// Secret setting holding the PKCS#8 private key (base64 DER).
pub const KEY_SETTING: &str = "mcp_tls_key";

/// The stored identity, generated (and stored) on first use.
pub fn identity(lib: &Library) -> Result<ServerIdentity> {
    load_or_create(
        || lib.get_setting(CERT_SETTING).ok().flatten(),
        || lib.get_secret_setting(KEY_SETTING).ok().flatten(),
        |cert, key| {
            lib.set_secret_setting(KEY_SETTING, key)?;
            lib.set_setting(CERT_SETTING, cert)
        },
    )
}

/// SHA-256 fingerprint of the stored certificate (created on first use), in
/// the colon-hex form of [`crypto::cert_sha256_hex`].
pub fn fingerprint(lib: &Library) -> Result<String> {
    identity(lib).map(|id| crypto::cert_sha256_hex(&id.cert_der))
}

/// Loads the identity through `get_cert`/`get_key`, or generates a new one and
/// hands it to `save` when nothing usable is stored (missing, corrupt, or key
/// and certificate not belonging together). A failed save is logged but not
/// fatal: the server still runs, it just gets a new certificate next start.
fn load_or_create(
    get_cert: impl Fn() -> Option<String>,
    get_key: impl Fn() -> Option<String>,
    save: impl FnOnce(&str, &str) -> Result<()>,
) -> Result<ServerIdentity> {
    if let Some(id) = load(get_cert(), get_key()) {
        return Ok(id);
    }
    let id = crypto::generate_identity()?;
    if let Err(e) = save(
        &STANDARD.encode(&id.cert_der),
        &STANDARD.encode(&id.key_der),
    ) {
        tracing::warn!("MCP: could not store the TLS identity: {e}");
    }
    Ok(id)
}

fn load(cert: Option<String>, key: Option<String>) -> Option<ServerIdentity> {
    let cert = STANDARD.decode(cert?.trim()).ok()?;
    let key = STANDARD.decode(key?.trim()).ok()?;
    let id = crypto::identity_from_der(cert, key).ok()?;
    // Building the rustls config verifies that key and certificate match.
    crypto::server_config(&id).ok()?;
    Some(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    /// In-memory stand-in for the settings/keyring, so the test never touches
    /// the user's Secret Service.
    #[derive(Default)]
    struct Store(RefCell<HashMap<&'static str, String>>);

    impl Store {
        fn run(&self) -> ServerIdentity {
            load_or_create(
                || self.0.borrow().get("cert").cloned(),
                || self.0.borrow().get("key").cloned(),
                |c, k| {
                    let mut m = self.0.borrow_mut();
                    m.insert("cert", c.to_string());
                    m.insert("key", k.to_string());
                    Ok(())
                },
            )
            .expect("identity")
        }
    }

    #[test]
    fn certificate_is_reused_across_restarts() {
        let store = Store::default();
        let first = store.run();
        let second = store.run();
        assert_eq!(first.cert_der, second.cert_der, "same certificate");
        assert_eq!(
            crypto::cert_sha256_hex(&first.cert_der),
            crypto::cert_sha256_hex(&second.cert_der)
        );
        assert!(crypto::server_config(&second).is_ok());
    }

    #[test]
    fn corrupt_or_mismatched_identity_is_replaced() {
        let store = Store::default();
        let first = store.run();
        // A key from another identity does not match the stored certificate.
        let other = crypto::generate_identity().unwrap();
        store
            .0
            .borrow_mut()
            .insert("key", STANDARD.encode(&other.key_der));
        let replaced = store.run();
        assert_ne!(first.cert_der, replaced.cert_der);
        assert!(crypto::server_config(&replaced).is_ok());

        store.0.borrow_mut().insert("cert", "not base64!".into());
        let again = store.run();
        assert!(crypto::server_config(&again).is_ok());
    }

    #[test]
    fn fingerprint_is_colon_hex_sha256() {
        let id = crypto::generate_identity().unwrap();
        let fp = crypto::cert_sha256_hex(&id.cert_der);
        assert_eq!(fp.len(), 32 * 3 - 1);
        assert!(
            fp.split(':')
                .all(|b| b.len() == 2 && b.chars().all(|c| c.is_ascii_hexdigit()))
        );
    }
}
