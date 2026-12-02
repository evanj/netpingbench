use std::future::{Future, poll_fn};
use std::io::{BufRead, BufReader, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use rustls::pki_types::CertificateDer;
use rustls::{CipherSuite, ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tonic::transport::{ClientTlsConfig, Endpoint};

use crate::echopb::EchoRequest;
use crate::echopb::echo_client::EchoClient;
use crate::tls;

const TEST_TIMEOUT: Duration = Duration::from_secs(5);

async fn start_grpc_server(
    tls_config: Option<tls::ServerTls>,
) -> (
    SocketAddr,
    tokio::task::JoinHandle<Result<(), tonic::transport::Error>>,
) {
    let reservation = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = reservation.local_addr().unwrap();
    let mut server = Box::pin(crate::serve_grpc(addr, Duration::ZERO, false, tls_config));
    // Release the port and poll serve immediately, before yielding to another task.
    // Its first poll binds the listener, so clients need no readiness sleeps.
    drop(reservation);
    poll_fn(|cx| {
        assert!(
            server.as_mut().poll(cx).is_pending(),
            "gRPC server exited during startup"
        );
        Poll::Ready(())
    })
    .await;
    (addr, tokio::spawn(server))
}

// Tonic's serve() keeps accepted sockets private. Inspect our process's TCP
// sockets through /dev/fd (available on macOS and Linux), without changing options.
fn assert_server_nodelay(addr: SocketAddr) {
    let descriptors: Vec<i32> = std::fs::read_dir("/dev/fd")
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter_map(|name| name.to_str()?.parse().ok())
        .collect();
    let mut connections = 0;
    for descriptor in descriptors {
        // SAFETY: dup accepts any integer descriptor, returning an error if it
        // has closed. Owning the duplicate prevents races with concurrent closes.
        let duplicate = unsafe { libc::dup(descriptor) };
        if duplicate < 0 {
            continue;
        }
        // SAFETY: dup returned a new, valid descriptor that we now own.
        let owned = unsafe { OwnedFd::from_raw_fd(duplicate) };
        let mut nodelay: libc::c_int = 0;
        let mut length = libc::socklen_t::try_from(size_of_val(&nodelay)).unwrap();
        // SAFETY: both output pointers refer to valid, correctly sized values.
        // Non-TCP descriptors return an error and are skipped.
        let result = unsafe {
            libc::getsockopt(
                owned.as_raw_fd(),
                libc::IPPROTO_TCP,
                libc::TCP_NODELAY,
                (&raw mut nodelay).cast(),
                &raw mut length,
            )
        };
        if result != 0 {
            continue;
        }
        let socket = TcpStream::from(owned);
        if socket.local_addr().ok() == Some(addr) && socket.peer_addr().is_ok() {
            connections += 1;
            assert_ne!(nodelay, 0, "TCP_NODELAY disabled on server socket {addr}");
        }
    }
    assert!(connections > 0, "no accepted TCP sockets found for {addr}");
}

fn messages() -> Vec<String> {
    vec![
        "ping\n".into(),
        "\n".into(),
        format!("{}\n", "x".repeat(65_536)),
    ]
}

fn client_config(cert: CertificateDer<'static>, preferred: CipherSuite) -> Arc<ClientConfig> {
    let mut roots = RootCertStore::empty();
    roots.add(cert).unwrap();
    let mut provider = rustls::crypto::aws_lc_rs::default_provider();
    provider
        .cipher_suites
        .sort_by_key(|s| s.suite() != preferred);
    Arc::new(
        ClientConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
}

fn blocking_echo<S: std::io::Read + Write>(stream: &mut S) {
    let expected = messages();
    let mut reader = BufReader::new(stream);
    // Multiple buffered lines, TLS record fragmentation, and persistent reuse.
    for _ in 0..2 {
        for message in &expected {
            reader.get_mut().write_all(message.as_bytes()).unwrap();
        }
        reader.get_mut().flush().unwrap();
        for message in &expected {
            let mut actual = String::new();
            reader.read_line(&mut actual).unwrap();
            assert_eq!(&actual, message);
        }
    }
}

#[test]
fn thread_echo_plaintext_and_tls_reconnects() {
    for enabled in [false, true] {
        let tls = tls::server_config().unwrap();
        let certificate = tls.certificate();
        let config = tls.tcp_config;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            if enabled {
                let (bad, _) = listener.accept().unwrap();
                assert!(
                    crate::run_thread_connection(bad, Duration::ZERO, Some(config.clone()))
                        .is_err()
                );
            }
            for _ in 0..2 {
                let (stream, _) = listener.accept().unwrap();
                crate::run_thread_connection(
                    stream,
                    Duration::ZERO,
                    enabled.then(|| config.clone()),
                )
                .unwrap();
            }
            if enabled {
                let (stream, _) = listener.accept().unwrap();
                assert!(
                    crate::run_thread_connection(stream, Duration::ZERO, Some(config)).is_err()
                );
            }
        });
        if enabled {
            let mut bad = TcpStream::connect(addr).unwrap();
            bad.write_all(b"not a TLS record\n").unwrap();
        }
        for attempt in 0..2 {
            let mut socket = TcpStream::connect(addr).unwrap();
            socket.set_read_timeout(Some(TEST_TIMEOUT)).unwrap();
            socket.set_write_timeout(Some(TEST_TIMEOUT)).unwrap();
            if enabled {
                let client = ClientConnection::new(
                    client_config(certificate.clone(), CipherSuite::TLS13_AES_128_GCM_SHA256),
                    "localhost".try_into().unwrap(),
                )
                .unwrap();
                let mut stream = StreamOwned::new(client, socket);
                blocking_echo(&mut stream);
                assert_server_nodelay(addr);
                assert_eq!(
                    stream.conn.protocol_version(),
                    Some(rustls::ProtocolVersion::TLSv1_3)
                );
                assert_eq!(
                    stream.conn.negotiated_cipher_suite().unwrap().suite(),
                    CipherSuite::TLS13_AES_128_GCM_SHA256
                );
                if attempt == 0 {
                    stream.conn.send_close_notify();
                    stream.flush().unwrap();
                } // The second connection closes without TLS close_notify.
            } else {
                blocking_echo(&mut socket);
                assert_server_nodelay(addr);
                socket.shutdown(Shutdown::Write).unwrap();
            }
        }
        if enabled {
            let socket = TcpStream::connect(addr).unwrap();
            socket.set_read_timeout(Some(TEST_TIMEOUT)).unwrap();
            socket.set_write_timeout(Some(TEST_TIMEOUT)).unwrap();
            let client = ClientConnection::new(
                client_config(certificate, CipherSuite::TLS13_AES_128_GCM_SHA256),
                "localhost".try_into().unwrap(),
            )
            .unwrap();
            let mut stream = StreamOwned::new(client, socket);
            stream.write_all(b"incomplete echo message").unwrap();
            stream.flush().unwrap();
        }
        server.join().unwrap();
    }
}

#[tokio::test]
async fn tokio_echo_plaintext_and_tls_reconnects() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        for enabled in [false, true] {
            let tls = tls::server_config().unwrap();
            let certificate = tls.certificate();
            let config = tls.tcp_config;
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(crate::tokio_echo_server(
                listener,
                Duration::ZERO,
                false,
                enabled.then_some(config),
            ));
            // Neither an idle nor a malformed handshake may block new clients.
            let idle = tokio::net::TcpStream::connect(addr).await.unwrap();
            if enabled {
                let mut bad = tokio::net::TcpStream::connect(addr).await.unwrap();
                bad.write_all(b"not a TLS record\n").await.unwrap();
            }
            for _ in 0..2 {
                let socket = tokio::net::TcpStream::connect(addr).await.unwrap();
                if enabled {
                    let mut stream = tokio_rustls::TlsConnector::from(client_config(
                        certificate.clone(),
                        CipherSuite::TLS13_AES_128_GCM_SHA256,
                    ))
                    .connect("localhost".try_into().unwrap(), socket)
                    .await
                    .unwrap();
                    assert_eq!(
                        stream
                            .get_ref()
                            .1
                            .negotiated_cipher_suite()
                            .unwrap()
                            .suite(),
                        CipherSuite::TLS13_AES_128_GCM_SHA256
                    );
                    async_echo(&mut stream).await;
                    assert_server_nodelay(addr);
                    stream.shutdown().await.unwrap();
                } else {
                    let mut socket = socket;
                    async_echo(&mut socket).await;
                    assert_server_nodelay(addr);
                    socket.shutdown().await.unwrap();
                }
            }
            drop(idle);
            server.abort();
        }
    })
    .await
    .expect("echo clients must finish despite idle/bad handshakes");
}

async fn async_echo<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(stream: &mut S) {
    let expected = messages();
    let mut reader = tokio::io::BufReader::new(stream);
    for _ in 0..2 {
        for message in &expected {
            reader
                .get_mut()
                .write_all(message.as_bytes())
                .await
                .unwrap();
        }
        reader.get_mut().flush().await.unwrap();
        for message in &expected {
            let mut actual = String::new();
            reader.read_line(&mut actual).await.unwrap();
            assert_eq!(&actual, message);
        }
    }
}

#[tokio::test]
async fn tokio_tls_abrupt_eof_only_allowed_between_messages() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        for truncated in [false, true] {
            let tls = tls::server_config().unwrap();
            let certificate = tls.certificate();
            let config = tls.tcp_config;
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                let stream = tls::accept(socket, config, "Tokio TCP").await.unwrap();
                let result = crate::tokio_echo_connection(stream, Duration::ZERO, false).await;
                assert_eq!(result.is_err(), truncated, "{result:?}");
            });
            let socket = tokio::net::TcpStream::connect(addr).await.unwrap();
            let mut stream = tokio_rustls::TlsConnector::from(client_config(
                certificate,
                CipherSuite::TLS13_AES_128_GCM_SHA256,
            ))
            .connect("localhost".try_into().unwrap(), socket)
            .await
            .unwrap();
            if truncated {
                stream.write_all(b"incomplete echo message").await.unwrap();
                stream.flush().await.unwrap();
            } else {
                async_echo(&mut stream).await;
            }
            drop(stream); // Deliberately omit TLS close_notify.
            server.await.unwrap();
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn grpc_plaintext_and_tls_reconnects() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        for enabled in [false, true] {
            let tls = tls::server_config().unwrap();
            let certificate = tls.certificate();
            let (addr, server) = start_grpc_server(enabled.then_some(tls)).await;
            let idle = tokio::net::TcpStream::connect(addr).await.unwrap();
            if enabled {
                let mut bad = tokio::net::TcpStream::connect(addr).await.unwrap();
                bad.write_all(b"not a TLS record\n").await.unwrap();
            }
            for _ in 0..2 {
                let scheme = if enabled { "https" } else { "http" };
                let mut endpoint = Endpoint::from_shared(format!("{scheme}://{addr}")).unwrap();
                if enabled {
                    let mut roots = RootCertStore::empty();
                    roots.add(certificate.clone()).unwrap();
                    endpoint = endpoint
                        .tls_config(ClientTlsConfig::new().trust_anchors(roots.roots))
                        .unwrap();
                }
                let mut client = EchoClient::new(endpoint.connect().await.unwrap());
                for input in ["ping".to_owned(), String::new(), "x".repeat(65_536)] {
                    let response = client
                        .echo(EchoRequest {
                            input: input.clone(),
                        })
                        .await
                        .unwrap();
                    assert_eq!(response.into_inner().output, input);
                    assert_server_nodelay(addr);
                }
            }
            drop(idle);
            server.abort();
        }
    })
    .await
    .expect("gRPC clients must finish despite idle/bad handshakes");
}

#[tokio::test]
async fn tls_follows_client_cipher_preference_and_negotiates_h2() {
    for preferred in [
        CipherSuite::TLS13_AES_128_GCM_SHA256,
        CipherSuite::TLS13_CHACHA20_POLY1305_SHA256,
    ] {
        let tls = tls::server_config().unwrap();
        let certificate = tls.certificate();
        let config = tls.tcp_config;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let stream = tls::accept(socket, config, "Tokio TCP").await.unwrap();
            assert_eq!(
                stream
                    .get_ref()
                    .1
                    .negotiated_cipher_suite()
                    .unwrap()
                    .suite(),
                preferred
            );
            assert_eq!(stream.get_ref().1.alpn_protocol(), Some(b"h2".as_slice()));
        });
        let mut client = (*client_config(certificate, preferred)).clone();
        client.alpn_protocols = vec![b"h2".to_vec()];
        let socket = tokio::net::TcpStream::connect(addr).await.unwrap();
        let stream = tokio_rustls::TlsConnector::from(Arc::new(client))
            .connect("localhost".try_into().unwrap(), socket)
            .await
            .unwrap();
        assert_eq!(
            stream
                .get_ref()
                .1
                .negotiated_cipher_suite()
                .unwrap()
                .suite(),
            preferred
        );
        server.await.unwrap();
    }
}

#[tokio::test]
async fn grpc_tls_follows_client_cipher_preference_and_negotiates_h2() {
    tokio::time::timeout(TEST_TIMEOUT, async {
        for preferred in [
            CipherSuite::TLS13_AES_128_GCM_SHA256,
            CipherSuite::TLS13_CHACHA20_POLY1305_SHA256,
        ] {
            let tls = tls::server_config().unwrap();
            let certificate = tls.certificate();
            let (addr, server) = start_grpc_server(Some(tls)).await;
            let mut config = (*client_config(certificate, preferred)).clone();
            config.alpn_protocols = vec![b"h2".to_vec()];
            let socket = tokio::net::TcpStream::connect(addr).await.unwrap();
            let stream = tokio_rustls::TlsConnector::from(Arc::new(config))
                .connect("localhost".try_into().unwrap(), socket)
                .await
                .unwrap();
            let session = stream.get_ref().1;
            assert_eq!(
                session.negotiated_cipher_suite().unwrap().suite(),
                preferred
            );
            assert_eq!(session.alpn_protocol(), Some(b"h2".as_slice()));
            assert_server_nodelay(addr);
            server.abort();
        }
    })
    .await
    .expect("gRPC TLS handshakes must finish");
}
