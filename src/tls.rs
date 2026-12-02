//! Shared TLS identity and defaults for all three benchmark servers.

use std::io;
use std::sync::{Arc, Once};
use std::time::Duration;

use rustls::pki_types::PrivatePkcs8KeyDer;
use rustls::{ServerConfig, ServerConnection};
use tokio::net::TcpStream;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;

pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

pub struct ServerTls {
    pub tcp_config: Arc<ServerConfig>,
    certificate: rcgen::Certificate,
    key: rcgen::KeyPair,
}

impl ServerTls {
    pub fn identity(&self) -> tonic::transport::Identity {
        tonic::transport::Identity::from_pem(
            pem::encode(&pem::Pem::new(
                "CERTIFICATE",
                self.certificate.der().to_vec(),
            )),
            pem::encode(&pem::Pem::new("PRIVATE KEY", self.key.serialize_der())),
        )
    }

    #[cfg(test)]
    pub fn certificate(&self) -> rustls::pki_types::CertificateDer<'static> {
        self.certificate.der().clone()
    }
}

/// One ECDSA P-256 identity per process. The Go benchmark client accepts this
/// self-signed identity without certificate/hostname verification, including by IP.
pub fn server_config() -> Result<ServerTls, Box<dyn std::error::Error>> {
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
    let cert = rcgen::CertificateParams::new(vec![
        "localhost".to_owned(),
        "127.0.0.1".to_owned(),
        "::1".to_owned(),
    ])?
    .self_signed(&key)?;
    let mut config = ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_no_client_auth()
    .with_single_cert(
        vec![cert.der().clone()],
        PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
    )?;
    // Keep rustls's cipher defaults and client preference order. In particular,
    // the Go client prefers TLS_AES_128_GCM_SHA256 when AES hardware is available.
    // Raw TCP clients need not offer ALPN; gRPC clients negotiate HTTP/2.
    config.alpn_protocols = vec![b"h2".to_vec()];
    Ok(ServerTls {
        tcp_config: Arc::new(config),
        certificate: cert,
        key,
    })
}

/// Log only the first successful handshake on each raw TCP listener, outside the echo loop.
pub fn log_negotiated(listener: &str, connection: &ServerConnection) {
    static THREAD: Once = Once::new();
    static TOKIO: Once = Once::new();
    let once = match listener {
        "thread TCP" => &THREAD,
        "Tokio TCP" => &TOKIO,
        _ => unreachable!("unknown TLS listener"),
    };
    once.call_once(|| {
        println!(
            "{listener} TLS negotiated: version={:?} cipher={:?} provider=aws-lc-rs alpn={:?}",
            connection.protocol_version(),
            connection.negotiated_cipher_suite().map(|s| s.suite()),
            connection.alpn_protocol().map(String::from_utf8_lossy),
        );
    });
}

pub async fn accept(
    socket: TcpStream,
    config: Arc<ServerConfig>,
    listener: &str,
) -> io::Result<TlsStream<TcpStream>> {
    let stream = tokio::time::timeout(HANDSHAKE_TIMEOUT, TlsAcceptor::from(config).accept(socket))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "TLS handshake timed out"))??;
    log_negotiated(listener, stream.get_ref().1);
    Ok(stream)
}
