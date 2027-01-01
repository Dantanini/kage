//! Shared TLS setup for outbound reqwest clients.

use std::sync::Once;

/// Install kage's process-wide rustls provider before constructing clients.
pub fn install_tls_provider() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
}

/// Build a client with kage's TLS settings, including outside the daemon.
pub fn client_builder() -> reqwest::ClientBuilder {
    install_tls_provider();
    reqwest::Client::builder()
}

/// Builder for the Telegram upload client. teloxide is on reqwest 0.11, whose
/// TLS comes from teloxide's native-tls backend (vendored OpenSSL, see
/// Cargo.toml) rather than the rustls provider above; it is built here so
/// every outbound client is still constructed in this one module.
pub(crate) fn telegram_client_builder() -> reqwest11::ClientBuilder {
    reqwest11::Client::builder()
}

/// Create a client with reqwest's default timeouts.
pub(crate) fn client() -> reqwest::Client {
    client_builder()
        .build()
        .expect("HTTP client initialization failed")
}

/// TLS for outbound websockets (the voice call relay, [`crate::voice_call`]):
/// kage's rustls provider with the bundled web PKI roots — same trust and the
/// same post-quantum preference as the reqwest clients above.
pub(crate) fn websocket_tls() -> tokio_tungstenite::Connector {
    install_tls_provider();
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    tokio_tungstenite::Connector::Rustls(std::sync::Arc::new(config))
}
