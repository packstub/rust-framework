//! The process's TLS crypto provider.

pub fn install_crypto_provider() {
    // aws-lc-rs prefers the hybrid post-quantum key exchange (X25519MLKEM768) and falls back to
    // X25519 when the server doesn't offer it. ring has no ML-KEM support.
    // Building any reqwest client without a provider panics, even for plain HTTP...
    #[cfg(not(target_arch = "wasm32"))]
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_installed_provider_prefers_post_quantum_key_exchange() {
        super::install_crypto_provider();

        let provider = rustls::crypto::CryptoProvider::get_default().expect("a provider is installed");

        assert_eq!(provider.kx_groups[0].name(), rustls::NamedGroup::X25519MLKEM768);
    }
    // On wasm32 reqwest goes through the runtime's `fetch`, which does its own TLS.
}
