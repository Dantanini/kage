//! The OpenSSL version shared by openssl-sys and Telegram's native-tls on Linux.
#[cfg(target_os = "linux")]
#[test]
fn outbound_tls_native_openssl_supports_hybrid_groups() {
    assert!(
        openssl::version::number() >= 0x3050_0000,
        "linked {}",
        openssl::version::version()
    );
}
