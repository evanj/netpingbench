mod tls;
#[cfg(test)]
mod tls_tests;

pub mod echopb {
    #![allow(clippy::pedantic, clippy::nursery)]
    tonic::include_proto!("echopb");
}

use std::io::BufRead;
use std::io::BufReader;
use std::io::Write;
use std::net::TcpListener;
use std::net::TcpStream;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use clap::Parser;
use echopb::EchoRequest;
use echopb::EchoResponse;
use echopb::echo_server::Echo;
use echopb::echo_server::EchoServer;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncWriteExt;
use tonic::Request;
use tonic::Response;
use tonic::Status;
use tonic::transport::{Server, ServerTlsConfig};

// Same as the Go version
const TCP_INITIAL_BUFFER_BYTES: usize = 4096;

#[derive(Debug)]
struct EchoService {
    burn_cpu_amount: Duration,
    handle_spawn_blocking: bool,
}

impl EchoService {
    const fn new(burn_cpu_amount: Duration, handle_spawn_blocking: bool) -> Self {
        Self {
            burn_cpu_amount,
            handle_spawn_blocking,
        }
    }
}

#[tonic::async_trait]
impl Echo for EchoService {
    async fn echo(&self, request: Request<EchoRequest>) -> Result<Response<EchoResponse>, Status> {
        tokio_burn_cpu(self.burn_cpu_amount, self.handle_spawn_blocking).await;
        let r = request.into_inner();
        Ok(tonic::Response::new(EchoResponse { output: r.input }))
    }
}

/// Uses amount CPU time synchronously. If `spawn_blocking` is true, it will run the [`burn_cpu`]
/// function on tokio's background thread pool using [`tokio::task::spawn_blocking`].
async fn tokio_burn_cpu(amount: Duration, spawn_blocking: bool) {
    if spawn_blocking {
        tokio::task::spawn_blocking(move || burn_cpu(amount))
            .await
            .unwrap();
    } else {
        burn_cpu(amount);
    }
}

#[derive(Parser)]
#[command(version, about, long_about = None)]
#[allow(clippy::struct_field_names)]
struct Args {
    /// Enable TLS on all listeners with a generated self-signed certificate.
    #[arg(long)]
    tls: bool,

    /// Address to listen on for the gRPC server.
    #[arg(long, default_value = "127.0.0.1:8003")]
    tcp_thread_listen_addr: String,

    /// Address to listen on for the gRPC server.
    #[arg(long, default_value = "127.0.0.1:8004")]
    tcp_tokio_listen_addr: String,

    /// Address to listen on for the gRPC server.
    #[arg(long, default_value = "127.0.0.1:8005")]
    grpc_listen_addr: String,

    /// CPU time to burn while handling a request.
    #[arg(long, value_parser=parse_go_duration, default_value = "0")]
    burn_cpu_amount: Duration,

    /// Disable tokio's LIFO slot optimization. See:
    /// <https://docs.rs/tokio/latest/tokio/runtime/struct.Builder.html#method.disable_lifo_slot>
    #[arg(long, default_value_t = false)]
    disable_lifo_slot: bool,

    /// Simulate using tokio's `spawn_blocking` to handle the request for both tokio TCP echo and
    /// tonic gRPC. If `burn_cpu_amount > 0`, the CPU time will be used by the spawned thread.
    #[arg(long, default_value_t = false)]
    handle_spawn_blocking: bool,
}

/// Parses a Go duration string into a Rust value. The `go-parse-duration` crate is more complete,
/// but it uses `chrono::Duration`. This version has no dependencies.
///
/// TODO: Support all Go units.
///
/// # Errors
/// * [`ParseDurationError`]: If the input arg is not parsable.
pub fn parse_go_duration(arg: &str) -> Result<Duration, ParseDurationError> {
    if let Some(no_units) = arg.strip_suffix("us") {
        let micros = no_units.parse().map_err(|_| ParseDurationError::new(arg))?;
        Ok(Duration::from_micros(micros))
    } else if let Some(no_units) = arg.strip_suffix("ms") {
        let millis = no_units.parse().map_err(|_| ParseDurationError::new(arg))?;
        Ok(Duration::from_millis(millis))
    } else if let Some(no_units) = arg.strip_suffix('s') {
        let seconds = no_units.parse().map_err(|_| ParseDurationError::new(arg))?;
        Ok(Duration::from_secs(seconds))
    } else if arg == "0" {
        Ok(Duration::ZERO)
    } else {
        Err(ParseDurationError::new(arg))
    }
}

#[derive(Debug)]
pub struct ParseDurationError {
    invalid_input: String,
}

impl ParseDurationError {
    #[must_use]
    pub fn new(invalid_input: &str) -> Self {
        Self {
            invalid_input: invalid_input.to_string(),
        }
    }
}

impl std::error::Error for ParseDurationError {}

impl std::fmt::Display for ParseDurationError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "invalid Go duration string {:#?}", self.invalid_input)
    }
}

/// Set the NOFILES rlimit on max open files to the max value. Go does this by default. See
/// syscall/rlimit.go:
/// <https://github.com/golang/go/blob/master/src/syscall/rlimit.go>
fn raise_nofile_rlimit() -> Result<(), std::io::Error> {
    // TODO: use nix for friendlier interface? libc has fewer dependencies

    // set max files to no limit: Go does this by default see syscall/rlimit.go
    // TODO: use nix for friendlier interface? libc has fewer dependencies
    let mut nofile_limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    let result = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut nofile_limit) };
    if result != 0 {
        return Err(std::io::Error::last_os_error());
    }

    nofile_limit.rlim_cur = nofile_limit.rlim_max;
    let result = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const nofile_limit) };
    if result != 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();

    raise_nofile_rlimit()?;
    let tls_config = if args.tls {
        println!("generating self-signed TLS certificate (rustls, aws-lc-rs defaults) ...");
        Some(tls::server_config()?)
    } else {
        None
    };

    println!(
        "listening for TCP thread connections on {} ...",
        args.tcp_thread_listen_addr
    );
    let tcp_thread_listener = TcpListener::bind(args.tcp_thread_listen_addr)?;

    let thread_tls_config = tls_config.as_ref().map(|tls| tls.tcp_config.clone());
    let thread_server_handle = thread::spawn(move || {
        run_thread_server(
            tcp_thread_listener,
            args.burn_cpu_amount,
            thread_tls_config.as_ref(),
        )
    });

    let tokio_handle = thread::spawn(move || {
        run_tokio(
            &args.grpc_listen_addr,
            &args.tcp_tokio_listen_addr,
            args.disable_lifo_slot,
            args.burn_cpu_amount,
            args.handle_spawn_blocking,
            tls_config,
        )
    });

    println!("waiting for server to exit (should never exit) ...");

    match thread_server_handle.join() {
        Ok(Ok(())) => {}
        Ok(Err(e)) => panic!("thread server returned error: {e:?}"),
        Err(e) => {
            panic!("thread server paniced: {e:?}")
        }
    }

    match tokio_handle.join() {
        Ok(Ok(())) => {}
        Ok(Err(e)) => panic!("tokio returned error: {e:?}"),
        Err(e) => {
            panic!("tokio paniced: {e:?}")
        }
    }

    Ok(())
}

/// Runs the Tokio event loop with TCP and gRPC echo implementations.
fn run_tokio(
    grpc_listen_addr: &str,
    tcp_tokio_listen_addr: &str,
    disable_lifo_slot: bool,
    burn_cpu_amount: Duration,
    handle_spawn_blocking: bool,
    tls_config: Option<tls::ServerTls>,
) -> Result<(), ErrorMessageOnly> {
    // Equivalent to tokio::runtime::Runtime::new()
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.enable_all();
    #[expect(clippy::manual_assert)]
    if disable_lifo_slot {
        // println!("disabling tokio LIFO slot optimization ...");
        // builder.disable_lifo_slot = true;
        // this became unstable at some point? this didn't seem to make a difference anyway
        panic!("TODO: implement: disable_lifo_slot requires tokio_unstable");
    }
    let runtime = builder.build()?;

    let rt_metrics = runtime.metrics();
    println!(
        "tokio runtime flavor={:?} num_workers={} std::thread::available_parallelism()={}",
        runtime.handle().runtime_flavor(),
        rt_metrics.num_workers(),
        std::thread::available_parallelism().unwrap(),
    );

    let grpc_listen_addr = grpc_listen_addr.to_string();
    let tcp_tokio_listen_addr = tcp_tokio_listen_addr.to_string();
    runtime.block_on(async move {
        tokio_main(
            grpc_listen_addr,
            tcp_tokio_listen_addr,
            burn_cpu_amount,
            handle_spawn_blocking,
            tls_config,
        )
        .await
    })?;
    Ok(())
}

async fn tokio_main(
    grpc_listen_addr: String,
    tcp_tokio_listen_addr: String,
    burn_cpu_amount: Duration,
    handle_spawn_blocking: bool,
    tls_config: Option<tls::ServerTls>,
) -> Result<(), ErrorMessageOnly> {
    println!("listening for Tokio TCP on {tcp_tokio_listen_addr} ...");
    let tcp_tokio_parsed: std::net::SocketAddr = tcp_tokio_listen_addr.parse()?;
    let tcp_tokio_listener =
        tokio::net::TcpListener::bind((tcp_tokio_parsed.ip(), tcp_tokio_parsed.port())).await?;
    let tokio_tcp_echo_handle = tokio::spawn(tokio_echo_server(
        tcp_tokio_listener,
        burn_cpu_amount,
        handle_spawn_blocking,
        tls_config.as_ref().map(|tls| tls.tcp_config.clone()),
    ));

    println!("listening for gRPC on {grpc_listen_addr} ...");
    let grpc_addr_parsed: std::net::SocketAddr = grpc_listen_addr.parse()?;

    serve_grpc(
        grpc_addr_parsed,
        burn_cpu_amount,
        handle_spawn_blocking,
        tls_config,
    )
    .await?;

    match tokio_tcp_echo_handle.await {
        Ok(echo_result) => match echo_result {
            Ok(()) => Ok(()),
            Err(e) => ErrorMessageOnly::err(e),
        },
        Err(e) => ErrorMessageOnly::err(e),
    }
}

async fn serve_grpc(
    addr: std::net::SocketAddr,
    burn_cpu_amount: Duration,
    handle_spawn_blocking: bool,
    tls_config: Option<tls::ServerTls>,
) -> Result<(), tonic::transport::Error> {
    let mut builder = Server::builder();
    if let Some(config) = tls_config {
        builder = builder.tls_config(
            ServerTlsConfig::new()
                .identity(config.identity())
                .timeout(tls::HANDSHAKE_TIMEOUT),
        )?;
    }
    builder
        .add_service(EchoServer::new(EchoService::new(
            burn_cpu_amount,
            handle_spawn_blocking,
        )))
        .serve(addr)
        .await
}

async fn tokio_echo_server(
    tcp_tokio_listener: tokio::net::TcpListener,
    burn_cpu_amount: Duration,
    handle_spawn_blocking: bool,
    tls_config: Option<Arc<rustls::ServerConfig>>,
) -> Result<(), std::io::Error> {
    loop {
        let (connection, _) = tcp_tokio_listener.accept().await?;
        // set nodelay for low latency
        connection.set_nodelay(true)?;
        let config = tls_config.clone();
        tokio::spawn(async move {
            let result = if let Some(config) = config {
                match tls::accept(connection, config, "Tokio TCP").await {
                    Ok(connection) => {
                        tokio_echo_connection(connection, burn_cpu_amount, handle_spawn_blocking)
                            .await
                    }
                    Err(error) => Err(error),
                }
            } else {
                tokio_echo_connection(connection, burn_cpu_amount, handle_spawn_blocking).await
            };
            if let Err(error) = result {
                eprintln!("Tokio echo connection failed: {error}");
            }
        });
    }
}

async fn tokio_echo_connection<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    connection: S,
    burn_cpu_amount: Duration,
    handle_spawn_blocking: bool,
) -> Result<(), tokio::io::Error> {
    let mut reader = tokio::io::BufReader::with_capacity(TCP_INITIAL_BUFFER_BYTES, connection);
    let mut buf = String::new();
    loop {
        buf.clear();
        match reader.read_line(&mut buf).await {
            // Echo is newline-framed. An abrupt TLS disconnect between complete
            // messages is harmless; a truncated message must still be rejected.
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof && buf.is_empty() => {
                return Ok(());
            }
            result => {
                result?;
            }
        }
        if buf.is_empty() {
            // connection closed: stop echoing
            break;
        }
        if !buf.ends_with('\n') {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "incomplete echo line",
            ));
        }

        tokio_burn_cpu(burn_cpu_amount, handle_spawn_blocking).await;
        reader.get_mut().write_all(buf.as_bytes()).await?;
        reader.get_mut().flush().await?;
    }

    reader.get_mut().shutdown().await
}

#[derive(Debug)]
struct ErrorMessageOnly {
    message: String,
}

impl ErrorMessageOnly {
    fn err<E: std::error::Error>(e: E) -> Result<(), Self> {
        Err(Self {
            message: format!("{e}"),
        })
    }
}

impl std::fmt::Display for ErrorMessageOnly {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> Result<(), std::fmt::Error> {
        write!(formatter, "{}", self.message)
    }
}

impl std::error::Error for ErrorMessageOnly {}

impl From<std::io::Error> for ErrorMessageOnly {
    fn from(err: std::io::Error) -> Self {
        Self {
            message: err.to_string(),
        }
    }
}

impl From<std::net::AddrParseError> for ErrorMessageOnly {
    fn from(err: std::net::AddrParseError) -> Self {
        Self {
            message: err.to_string(),
        }
    }
}

impl From<tonic::transport::Error> for ErrorMessageOnly {
    fn from(err: tonic::transport::Error) -> Self {
        Self {
            message: err.to_string(),
        }
    }
}

fn run_thread_server(
    listener: TcpListener,
    burn_cpu_amount: Duration,
    tls_config: Option<&Arc<rustls::ServerConfig>>,
) -> Result<(), ErrorMessageOnly> {
    for connection_result in listener.incoming() {
        let connection = connection_result?;
        let config = tls_config.cloned();
        thread::spawn(move || {
            if let Err(error) = run_thread_connection(connection, burn_cpu_amount, config) {
                eprintln!("thread echo connection failed: {error}");
            }
        });
    }
    drop(listener);
    Ok(())
}

fn run_thread_connection(
    socket: TcpStream,
    burn_cpu_amount: Duration,
    config: Option<Arc<rustls::ServerConfig>>,
) -> Result<(), Box<dyn std::error::Error>> {
    // set nodelay for low latency
    socket.set_nodelay(true)?;
    if let Some(config) = config {
        socket.set_read_timeout(Some(tls::HANDSHAKE_TIMEOUT))?;
        socket.set_write_timeout(Some(tls::HANDSHAKE_TIMEOUT))?;
        let mut connection = rustls::ServerConnection::new(config)?;
        while connection.is_handshaking() {
            connection.complete_io(&mut &socket)?;
        }
        socket.set_read_timeout(None)?;
        socket.set_write_timeout(None)?;
        tls::log_negotiated("thread TCP", &connection);
        let mut stream = rustls::StreamOwned::new(connection, socket);
        run_thread_echo(&mut stream, burn_cpu_amount)?;
        stream.conn.send_close_notify();
        // All echo data has already been flushed. The peer may have closed its
        // socket, so failure to send this final close notification is harmless.
        let _ = stream.flush();
    } else {
        run_thread_echo(socket, burn_cpu_amount)?;
    }
    Ok(())
}

/// Uses user CPU time until amount time has passed. Does nothing if amount <= 0.
/// This simulates executing synchronous code that takes a while, e.g. compressing a large block
/// of data, or generating an asymmetric key pair.
fn burn_cpu(amount: Duration) {
    if amount > Duration::ZERO {
        let start = std::time::Instant::now();
        while start.elapsed() < amount {}
    }
}

fn run_thread_echo<S: std::io::Read + Write>(
    connection: S,
    burn_cpu_amount: Duration,
) -> Result<(), std::io::Error> {
    let mut reader = BufReader::with_capacity(TCP_INITIAL_BUFFER_BYTES, connection);
    let mut buf = String::new();
    loop {
        buf.clear();
        match reader.read_line(&mut buf) {
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof && buf.is_empty() => {
                return Ok(());
            }
            result => {
                result?;
            }
        }
        if buf.is_empty() {
            // connection closed: stop echoing
            break;
        }
        if !buf.ends_with('\n') {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "incomplete echo line",
            ));
        }

        burn_cpu(burn_cpu_amount);

        reader.get_mut().write_all(buf.as_bytes())?;
        reader.get_mut().flush()?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    #[test]
    fn test_go_parse_duration() {
        struct TestDefinition<'a> {
            input: &'a str,
            expected: Duration,
        }
        let tests = vec![
            TestDefinition {
                input: "0",
                expected: Duration::from_secs(0),
            },
            TestDefinition {
                input: "1s",
                expected: Duration::from_secs(1),
            },
            TestDefinition {
                input: "1000ms",
                expected: Duration::from_secs(1),
            },
            TestDefinition {
                input: "42us",
                expected: Duration::from_micros(42),
            },
        ];

        for test in tests {
            let actual = super::parse_go_duration(test.input).unwrap();
            assert_eq!(actual, test.expected);
        }

        let invalid_inputs = vec![
            "1",
            "0xa6s",
            "1a5s",
            "1h",
            "-2s",
            "100sms",
            "5ns",
            "100us100ms",
            "100msus",
        ];
        for input in invalid_inputs {
            let err = super::parse_go_duration(input).unwrap_err();
            assert!(
                err.to_string().contains("invalid Go duration string \""),
                "unexpected err={err}",
            );
        }
    }
}
