//! The process's TLS crypto provider.

pub fn install_crypto_provider() {
    // Reqwest is built without a provider of its own, which would compile aws-lc's C sources on every cold build.
    // Building any reqwest client without one panics, even for plain HTTP...
    #[cfg(not(target_arch = "wasm32"))]
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
    // On wasm32 reqwest goes through the runtime's `fetch`, which does its own TLS.
}
