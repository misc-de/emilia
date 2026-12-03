//! The one TLS crypto backend of all of Emilia's rustls connections.
//!
//! aws-lc-rs, because it offers the hybrid post-quantum key exchange
//! X25519MLKEM768 (ML-KEM-768 combined with X25519) and prefers it: traffic
//! recorded today cannot be decrypted later by a quantum computer. Hybrid, so
//! the session key stays as strong as plain X25519 should ML-KEM ever fall.
//! A peer without it (older Emilia, most web servers today, cast devices)
//! negotiates X25519 as before, so nothing breaks. Device sync, where both
//! ends are Emilia, gets it on every connection.
//!
//! Signatures and certificates stay classical: the web PKI has no
//! post-quantum certificates yet, and authentication only has to hold while a
//! connection is made, unlike the secrecy of what it carried.
//!
//! ureq 2 builds its own default TLS config on *ring*, which it compiles in
//! regardless; [`http_agent`] hands it the config built here instead.

use std::sync::{Arc, OnceLock};

use rustls::ClientConfig;
use rustls::crypto::CryptoProvider;

/// The crypto provider every rustls config in Emilia is built with.
pub fn provider() -> Arc<CryptoProvider> {
    static PROVIDER: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
    PROVIDER
        .get_or_init(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
        .clone()
}

/// Makes [`provider`] the process default, so a config built with plain
/// `ClientConfig::builder()` (by a dependency) neither panics on the two
/// providers compiled in nor falls back to *ring*. Call once at startup.
pub fn install_default() {
    // Err only if one is installed already — then that one stays.
    let _ = CryptoProvider::install_default((*provider()).clone());
}

/// Client config for the web: Mozilla's root store (the one ureq uses), TLS
/// 1.2 and 1.3, post-quantum key exchange preferred.
pub fn web_client_config() -> Arc<ClientConfig> {
    static CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let roots = rustls::RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            };
            let config = ClientConfig::builder_with_provider(provider())
                .with_safe_default_protocol_versions()
                .expect("aws-lc-rs supports TLS 1.2 and 1.3")
                .with_root_certificates(roots)
                .with_no_client_auth();
            Arc::new(config)
        })
        .clone()
}

/// `ureq::AgentBuilder::new()` with [`web_client_config`]: use it for every
/// agent, so HTTPS goes through aws-lc-rs and not ureq's *ring* default.
pub fn http_agent() -> ureq::AgentBuilder {
    ureq::AgentBuilder::new().tls_config(web_client_config())
}

/// Shared agent for one-off requests (instead of `ureq::get`/`ureq::post`,
/// which use ureq's *ring* default agent).
pub fn shared_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| http_agent().build())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::NamedGroup;

    #[test]
    fn post_quantum_key_exchange_comes_first() {
        let groups: Vec<NamedGroup> = provider().kx_groups.iter().map(|g| g.name()).collect();
        assert_eq!(
            groups.first(),
            Some(&NamedGroup::X25519MLKEM768),
            "{groups:?}"
        );
        // The classical fallback for peers without ML-KEM stays on offer.
        assert!(groups.contains(&NamedGroup::X25519), "{groups:?}");
    }

    #[test]
    fn web_config_uses_this_provider_with_tls12_fallback() {
        let config = web_client_config();
        let kx = config.crypto_provider().kx_groups[0].name();
        assert_eq!(kx, NamedGroup::X25519MLKEM768);
        let suites = &config.crypto_provider().cipher_suites;
        assert!(
            suites
                .iter()
                .any(|s| s.version() == &rustls::version::TLS13)
        );
        // Older servers (and cast devices) still speak only TLS 1.2.
        assert!(
            suites
                .iter()
                .any(|s| s.version() == &rustls::version::TLS12)
        );
    }
}
