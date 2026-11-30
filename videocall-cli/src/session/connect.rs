/*
 * Copyright 2025 Security Union LLC
 *
 * Licensed under either of
 *
 * * Apache License, Version 2.0
 *   (http://www.apache.org/licenses/LICENSE-2.0)
 * * MIT license
 *   (http://opensource.org/licenses/MIT)
 *
 * at your option.
 *
 * Unless you explicitly state otherwise, any contribution intentionally
 * submitted for inclusion in the work by you, as defined in the Apache-2.0
 * license, shall be dual licensed as above, without any additional terms or
 * conditions.
 */

//! Opening a connection to the relay: the TLS client config both
//! transports share (one rustls provider, the system roots or the
//! `--insecure-skip-verify` verifier, TLS 1.3), our own quinn transport
//! config, the `/lobby` URL. The room token is fetched separately (the
//! client core holds one and reuses it while it is valid).

use std::sync::Arc;
use std::time::Duration;

use tracing::warn;
use web_transport_quinn::quinn;
use web_transport_quinn::quinn::crypto::rustls::QuicClientConfig;
use web_transport_quinn::quinn::rustls;

/// Concurrent inbound uni streams we let the relay open. The relay sends one
/// stream per media packet and stream credit comes back about one round trip
/// after a stream is read, so this bounds throughput at `limit / RTT`: 1000
/// carries 5000 packets/s at 200 ms, far above a large meeting's rate.
/// Quinn's default (100) caps a 200 ms link at about 500 packets/s.
pub const MAX_INCOMING_UNI_STREAMS: u32 = 1000;
/// Connection-level receive window. Large enough for a burst of keyframes
/// from many peers on a long-RTT link (bandwidth-delay product).
pub const RECEIVE_WINDOW: u32 = 16 * 1024 * 1024;
/// QUIC keep-alive. Keeps NAT bindings open and lets idle detection work
/// while nobody else is in the room.
pub const KEEP_ALIVE: Duration = Duration::from_secs(4);
/// QUIC idle timeout: no packet of any kind (keep-alives included) for this
/// long and the connection is dead. Several keep-alive periods, so a few
/// lost packets on a lossy link never trip it.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(20);

/// Why a connect attempt failed.
#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    /// Retrying cannot help (meeting gone, device revoked, bad config).
    #[error("{0}")]
    Fatal(String),
    /// Network trouble or a busy server: try again later.
    #[error("{0}")]
    Transient(String),
}

/// The relay URL for `room_token`: `/lobby?token=...`, nothing else kept.
pub fn lobby_url(relay: &url::Url, room_token: &str) -> url::Url {
    let mut url = relay.clone();
    url.set_path("/lobby");
    url.set_query(None);
    url.query_pairs_mut().append_pair("token", room_token);
    url
}

/// The quinn transport settings for a media receiver (see the constants).
pub fn transport_config() -> quinn::TransportConfig {
    let mut transport = quinn::TransportConfig::default();
    transport.max_concurrent_uni_streams(MAX_INCOMING_UNI_STREAMS.into());
    transport.receive_window(RECEIVE_WINDOW.into());
    transport.keep_alive_interval(Some(KEEP_ALIVE));
    // 20 s always fits a VarInt of milliseconds.
    if let Ok(idle) = quinn::IdleTimeout::try_from(IDLE_TIMEOUT) {
        transport.max_idle_timeout(Some(idle));
    }
    transport
}

/// The TLS client config for one connection: web-transport-quinn's crypto
/// provider (the only one in the tree we pick), TLS 1.3, the system roots
/// (or no verification with `insecure_skip_verify`), offering `alpn`.
pub fn tls_config(
    insecure_skip_verify: bool,
    keylog: bool,
    alpn: &[u8],
) -> Result<rustls::ClientConfig, ConnectError> {
    let provider = web_transport_quinn::crypto::default_provider();
    let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| ConnectError::Fatal(format!("TLS setup failed: {e}")))?;
    let mut crypto = if insecure_skip_verify {
        warn!("Skipping TLS certificate verification - connection is insecure!");
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoCertificateVerification(provider)))
            .with_no_client_auth()
    } else {
        let mut roots = rustls::RootCertStore::empty();
        let native = rustls_native_certs::load_native_certs();
        for err in native.errors {
            warn!("failed to load a system root certificate: {err}");
        }
        for cert in native.certs {
            if let Err(e) = roots.add(cert) {
                warn!("failed to add a system root certificate: {e}");
            }
        }
        builder.with_root_certificates(roots).with_no_client_auth()
    };
    crypto.alpn_protocols = vec![alpn.to_vec()];
    if keylog {
        crypto.key_log = Arc::new(rustls::KeyLogFile::new());
    }
    Ok(crypto)
}

/// A WebTransport client with our transport config. Built per attempt, so a
/// changed network (new interface, new address) gets a fresh socket.
pub fn build_client(
    insecure_skip_verify: bool,
    keylog: bool,
) -> Result<(web_transport_quinn::Client, quinn::Endpoint), ConnectError> {
    let crypto = tls_config(
        insecure_skip_verify,
        keylog,
        web_transport_quinn::ALPN.as_bytes(),
    )?;
    let quic = QuicClientConfig::try_from(crypto)
        .map_err(|e| ConnectError::Fatal(format!("QUIC TLS setup failed: {e}")))?;
    let mut config = quinn::ClientConfig::new(Arc::new(quic));
    config.transport_config(Arc::new(transport_config()));

    let endpoint = bind_endpoint()?;
    Ok((
        web_transport_quinn::Client::new(endpoint.clone(), config),
        endpoint,
    ))
}

/// A client endpoint on an ephemeral port: dual-stack first, IPv4 if the
/// host has IPv6 disabled.
fn bind_endpoint() -> Result<quinn::Endpoint, ConnectError> {
    let v6: std::net::SocketAddr = (std::net::Ipv6Addr::UNSPECIFIED, 0).into();
    let v4: std::net::SocketAddr = (std::net::Ipv4Addr::UNSPECIFIED, 0).into();
    quinn::Endpoint::client(v6)
        .or_else(|_| quinn::Endpoint::client(v4))
        .map_err(|e| ConnectError::Transient(format!("couldn't open a UDP socket: {e}")))
}

/// Accepts any server certificate (`--insecure-skip-verify`, testing only).
/// Signatures are still checked so the handshake itself is well formed.
#[derive(Debug)]
struct NoCertificateVerification(web_transport_quinn::crypto::Provider);

impl rustls::client::danger::ServerCertVerifier for NoCertificateVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lobby_url_carries_only_the_token() {
        let relay = url::Url::parse("https://relay.example:4433/old/path?x=1").unwrap();
        let url = lobby_url(&relay, "a.b+c");
        assert_eq!(
            url.as_str(),
            "https://relay.example:4433/lobby?token=a.b%2Bc"
        );
    }

    #[test]
    fn lobby_url_keeps_a_websocket_scheme() {
        let relay = url::Url::parse("wss://ws.example/x").unwrap();
        assert_eq!(
            lobby_url(&relay, "t").as_str(),
            "wss://ws.example/lobby?token=t"
        );
    }

    #[test]
    fn transport_config_builds() {
        // Exercises the VarInt conversions; a panic here would be at startup.
        let _ = transport_config();
    }
}
