//! Loopback MCP endpoint: endpoint file, wire authentication and connection
//! handling.
//!
//! The stdio bridge (`nullpunkt --mcp`) connects to `127.0.0.1:<port>`
//! and authenticates with the random token from `mcp-endpoint.json`. The wire
//! protocol is newline-delimited UTF-8 JSON:
//!
//! 1. Client → server (within 5 s): `{"type":"hello","version":1,"token":"..."}`
//! 2. Server → client: `{"type":"welcome","version":1}` (or `{"type":"error",...}`)
//! 3. Both directions: one MCP JSON-RPC 2.0 message per line.
//!
//! Limits: lines up to 8 MiB, at most 4 authenticated connections, at most 4
//! in-flight requests per connection, responses written through one writer task
//! per connection. The server binds loopback only and never logs the token.

use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use db_core::DbError;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};

use super::McpDispatch;

/// Version of `mcp-endpoint.json`.
pub const ENDPOINT_FILE_VERSION: u32 = 1;
/// Maximum line length in either direction (8 MiB).
pub const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
/// Time the client has to send its `hello` line.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum concurrent authenticated connections.
pub const MAX_CLIENTS: u32 = 4;
/// Maximum in-flight JSON-RPC requests per connection.
pub const MAX_IN_FLIGHT: usize = 4;

/// On-disk endpoint descriptor. Contains the bearer token, so `Debug` redacts it
/// and it is never logged or included in status/error messages.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndpointFile {
    pub version: u32,
    pub port: u16,
    pub token: String,
    pub pid: u32,
}

impl std::fmt::Debug for EndpointFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EndpointFile")
            .field("version", &self.version)
            .field("port", &self.port)
            .field("token", &"<redacted>")
            .field("pid", &self.pid)
            .finish()
    }
}

impl EndpointFile {
    /// Read and validate an endpoint file. Error messages never include the
    /// file contents or the token.
    pub fn read(path: &Path) -> io::Result<Self> {
        let content = fs::read_to_string(path)?;
        let file: EndpointFile = serde_json::from_str(&content)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid MCP endpoint file"))?;
        if file.version != ENDPOINT_FILE_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported MCP endpoint file version",
            ));
        }
        if file.port == 0 || file.token.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid MCP endpoint file",
            ));
        }
        Ok(file)
    }

    /// Write the endpoint file atomically: temp file in the same directory,
    /// `sync_all`, then persist.
    pub fn write_atomic(&self, path: &Path) -> Result<(), DbError> {
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(dir).map_err(|err| {
            DbError::Io(format!(
                "failed to create config directory {}: {err}",
                dir.display()
            ))
        })?;

        let mut bytes = serde_json::to_vec(self)
            .map_err(|err| DbError::Internal(format!("failed to serialize MCP endpoint: {err}")))?;
        bytes.push(b'\n');

        let mut temp = tempfile::NamedTempFile::new_in(dir).map_err(|err| {
            DbError::Io(format!(
                "failed to create temporary MCP endpoint file in {}: {err}",
                dir.display()
            ))
        })?;
        temp.write_all(&bytes)
            .map_err(|err| DbError::Io(format!("failed to write MCP endpoint file: {err}")))?;
        // Unix: restrict the token file to the current user (0600).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let permissions = fs::Permissions::from_mode(0o600);
            temp.as_file()
                .set_permissions(permissions)
                .map_err(|err| DbError::Io(format!("failed to secure MCP endpoint file: {err}")))?;
        }
        // Windows: the file lives under %APPDATA%/app.nullpunkt.client,
        // which is already restricted to the current user account.
        temp.as_file()
            .sync_all()
            .map_err(|err| DbError::Io(format!("failed to sync MCP endpoint file: {err}")))?;
        temp.persist(path).map_err(|err| {
            DbError::Io(format!(
                "failed to replace MCP endpoint file {}: {}",
                path.display(),
                err.error
            ))
        })?;
        Ok(())
    }
}

/// Remove the endpoint file, ignoring a missing file.
pub(crate) fn remove_endpoint_file(path: &Path) {
    if let Err(err) = fs::remove_file(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        tracing::debug!(error_kind = "io", "failed to remove MCP endpoint file");
    }
}

/// Generate a 32-byte random token, hex-encoded to 64 characters.
pub(crate) fn generate_token() -> Result<String, DbError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|err| DbError::Internal(format!("failed to generate MCP token: {err}")))?;
    Ok(hex_encode(&bytes))
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Constant-time byte comparison (length check + XOR fold).
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Errors from reading one protocol line.
#[derive(Debug)]
pub enum LineError {
    Io(io::Error),
    TooLong,
    InvalidUtf8,
}

impl From<io::Error> for LineError {
    fn from(err: io::Error) -> Self {
        LineError::Io(err)
    }
}

/// Read one newline-terminated UTF-8 line (newline stripped) with a hard byte
/// limit. Empty input at EOF returns `Ok(None)`; a final unterminated line is
/// returned as-is. A line longer than `max_bytes` returns `Err(TooLong)` and
/// stops consuming immediately so the connection can be closed.
pub async fn read_line_limited<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<String>, LineError> {
    let mut line: Vec<u8> = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if line.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            if line.len() + pos > max_bytes {
                return Err(LineError::TooLong);
            }
            line.extend_from_slice(&available[..pos]);
            reader.consume(pos + 1);
            break;
        }
        let len = available.len();
        if line.len() + len > max_bytes {
            return Err(LineError::TooLong);
        }
        line.extend_from_slice(available);
        reader.consume(len);
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    String::from_utf8(line)
        .map(Some)
        .map_err(|_| LineError::InvalidUtf8)
}

#[derive(Deserialize)]
struct Hello {
    #[serde(rename = "type")]
    kind: String,
    version: u32,
    token: String,
}

/// Outcome of the first-line handshake.
#[derive(Debug)]
pub enum HandshakeError {
    Timeout,
    InvalidMessage,
    InvalidToken,
    TooManyConnections,
    Io(String),
}

async fn send_wire_error<S: AsyncWrite + Unpin>(stream: &mut S, message: &str) {
    let line = serde_json::json!({ "type": "error", "message": message }).to_string();
    let _ = stream.write_all(line.as_bytes()).await;
    let _ = stream.write_all(b"\n").await;
    let _ = stream.flush().await;
}

/// Perform the hello/welcome handshake with a configurable timeout.
///
/// `current_token` is called at comparison time so a token rotation cannot be
/// raced by a connection accepted just before the rotation. `admit` reserves a
/// client slot after authentication succeeds and before `welcome` is sent; its
/// return value is passed back on success. Error messages sent on the wire are
/// generic and never echo the token.
pub async fn handshake_with_timeout<S, G>(
    stream: &mut S,
    current_token: impl Fn() -> String,
    timeout: Duration,
    admit: impl FnOnce() -> Option<G>,
) -> Result<G, HandshakeError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let line = match tokio::time::timeout(timeout, async {
        // Capacity 1 avoids reading past the newline, so the stream can be
        // reused for the JSON-RPC framing right after the handshake.
        let mut reader = BufReader::with_capacity(1, &mut *stream);
        read_line_limited(&mut reader, MAX_LINE_BYTES).await
    })
    .await
    {
        Err(_) => {
            send_wire_error(stream, "handshake timed out").await;
            return Err(HandshakeError::Timeout);
        }
        Ok(Err(LineError::Io(err))) => return Err(HandshakeError::Io(err.to_string())),
        Ok(Err(_)) => {
            send_wire_error(stream, "handshake failed").await;
            return Err(HandshakeError::InvalidMessage);
        }
        Ok(Ok(None)) => {
            send_wire_error(stream, "handshake failed").await;
            return Err(HandshakeError::InvalidMessage);
        }
        Ok(Ok(Some(line))) => line,
    };

    let hello: Hello = match serde_json::from_str(&line) {
        Ok(hello) => hello,
        Err(_) => {
            send_wire_error(stream, "handshake failed").await;
            return Err(HandshakeError::InvalidMessage);
        }
    };
    if hello.kind != "hello" || hello.version != 1 {
        send_wire_error(stream, "handshake failed").await;
        return Err(HandshakeError::InvalidMessage);
    }
    let expected = current_token();
    if !constant_time_eq(hello.token.as_bytes(), expected.as_bytes()) {
        send_wire_error(stream, "authentication failed").await;
        return Err(HandshakeError::InvalidToken);
    }

    let Some(guard) = admit() else {
        send_wire_error(stream, "too many connections").await;
        return Err(HandshakeError::TooManyConnections);
    };

    let welcome = r#"{"type":"welcome","version":1}"#;
    let written = async {
        stream.write_all(welcome.as_bytes()).await?;
        stream.write_all(b"\n").await?;
        stream.flush().await
    }
    .await;
    match written {
        Ok(()) => Ok(guard),
        Err(err) => Err(HandshakeError::Io(err.to_string())),
    }
}

/// Decrements the connected-client counter when a connection ends (including
/// when the task is aborted) and emits a status update.
struct ClientGuard {
    mcp: super::McpState,
}

impl Drop for ClientGuard {
    fn drop(&mut self) {
        self.mcp
            .inner
            .clients_connected
            .fetch_sub(1, Ordering::SeqCst);
        self.mcp.emit_status();
    }
}

fn try_acquire_client(mcp: &super::McpState) -> Option<ClientGuard> {
    let counter = &mcp.inner.clients_connected;
    let mut current = counter.load(Ordering::SeqCst);
    loop {
        if current >= MAX_CLIENTS {
            return None;
        }
        match counter.compare_exchange_weak(
            current,
            current + 1,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => {
                return Some(ClientGuard { mcp: mcp.clone() });
            }
            Err(actual) => current = actual,
        }
    }
}

/// Wait until the shutdown watch is set to `true` (or its sender is dropped).
pub(crate) async fn shutdown_requested(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
}

/// Runtime state of one running listener generation.
pub(crate) struct EndpointRuntime {
    pub(crate) port: u16,
    pub(crate) token: Arc<RwLock<String>>,
    pub(crate) shutdown: watch::Sender<bool>,
    pub(crate) accept_handle: JoinHandle<()>,
    pub(crate) connection_handles: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

/// Spawn the accept loop for `listener`.
pub(crate) fn spawn_accept_loop<D: McpDispatch>(
    listener: TcpListener,
    token: Arc<RwLock<String>>,
    dispatch: D,
    mcp: super::McpState,
    mut shutdown: watch::Receiver<bool>,
    connection_handles: Arc<Mutex<Vec<JoinHandle<()>>>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let conn_shutdown = shutdown.clone();
            tokio::select! {
                biased;
                _ = shutdown_requested(&mut shutdown) => break,
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, _addr)) => {
                            let token = Arc::clone(&token);
                            let dispatch = dispatch.clone();
                            let mcp_conn = mcp.clone();
                            let handle = tokio::spawn(async move {
                                handle_connection(stream, token, dispatch, mcp_conn, conn_shutdown).await;
                            });
                            let mut handles = connection_handles
                                .lock()
                                .unwrap_or_else(|err| err.into_inner());
                            handles.retain(|handle| !handle.is_finished());
                            handles.push(handle);
                        }
                        Err(_) => {
                            tracing::debug!(error_kind = "io", "MCP accept failed");
                        }
                    }
                }
            }
        }
    })
}

/// Handle one accepted TCP connection: authenticate, then serve newline-delimited
/// MCP JSON-RPC until either side closes or shutdown is requested.
pub async fn handle_connection<D: McpDispatch>(
    mut stream: TcpStream,
    token: Arc<RwLock<String>>,
    dispatch: D,
    mcp: super::McpState,
    mut shutdown: watch::Receiver<bool>,
) {
    let token_closure = {
        let token = Arc::clone(&token);
        move || token.read().unwrap_or_else(|err| err.into_inner()).clone()
    };
    let guard = match handshake_with_timeout(&mut stream, token_closure, HANDSHAKE_TIMEOUT, || {
        try_acquire_client(&mcp)
    })
    .await
    {
        Ok(guard) => guard,
        Err(_) => {
            tracing::debug!(error_kind = "handshake", "MCP connection rejected");
            return;
        }
    };

    mcp.emit_status();

    let (read_half, mut write_half) = stream.into_split();
    let (tx, mut rx) = mpsc::channel::<String>(64);
    let writer = tokio::spawn(async move {
        while let Some(line) = rx.recv().await {
            let ok = async {
                write_half.write_all(line.as_bytes()).await?;
                write_half.write_all(b"\n").await?;
                write_half.flush().await
            }
            .await
            .is_ok();
            if !ok {
                break;
            }
        }
    });

    let mut reader = BufReader::new(read_half);
    let semaphore = Arc::new(Semaphore::new(MAX_IN_FLIGHT));
    let mut in_flight: JoinSet<()> = JoinSet::new();

    loop {
        while in_flight.try_join_next().is_some() {}

        let read_result = tokio::select! {
            biased;
            _ = shutdown_requested(&mut shutdown) => break,
            result = read_line_limited(&mut reader, MAX_LINE_BYTES) => result,
        };
        let line = match read_result {
            Ok(Some(line)) => line,
            Ok(None) | Err(LineError::TooLong) | Err(LineError::InvalidUtf8) => break,
            Err(LineError::Io(_)) => break,
        };

        let permit = tokio::select! {
            biased;
            _ = shutdown_requested(&mut shutdown) => break,
            permit = Arc::clone(&semaphore).acquire_owned() => match permit {
                Ok(permit) => permit,
                Err(_) => break,
            },
        };

        let dispatch = dispatch.clone();
        let tx = tx.clone();
        in_flight.spawn(async move {
            let _permit = permit;
            if let Some(response) = dispatch.handle_line(line).await {
                let _ = tx.send(response).await;
            }
        });
    }

    drop(tx);
    in_flight.abort_all();
    while in_flight.join_next().await.is_some() {}
    let _ = writer.await;
    drop(guard);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use tokio::io::AsyncBufReadExt;
    use tokio::net::TcpStream as TestStream;

    async fn read_wire_line(stream: &mut TestStream) -> serde_json::Value {
        let mut reader = BufReader::new(stream);
        let line = read_line_limited(&mut reader, 4096).await.unwrap().unwrap();
        serde_json::from_str(&line).unwrap()
    }

    async fn start_server(
        token: &'static str,
        timeout: Duration,
        admit: bool,
    ) -> (SocketAddr, JoinHandle<Result<(), HandshakeError>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let expected = token.to_string();
            handshake_with_timeout(
                &mut stream,
                move || expected.clone(),
                timeout,
                move || admit.then_some(()),
            )
            .await
        });
        (addr, handle)
    }

    #[tokio::test]
    async fn handshake_accepts_valid_token_over_loopback() {
        let (addr, server) = start_server("deadbeef", Duration::from_secs(1), true).await;
        let mut client = TestStream::connect(addr).await.unwrap();
        client
            .write_all(b"{\"type\":\"hello\",\"version\":1,\"token\":\"deadbeef\"}\n")
            .await
            .unwrap();
        client.flush().await.unwrap();
        let response = read_wire_line(&mut client).await;
        assert_eq!(response["type"], "welcome");
        assert_eq!(response["version"], 1);
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn handshake_rejects_wrong_token_without_echoing_it() {
        let (addr, server) = start_server("right-token", Duration::from_secs(1), true).await;
        let mut client = TestStream::connect(addr).await.unwrap();
        client
            .write_all(b"{\"type\":\"hello\",\"version\":1,\"token\":\"wrong-token\"}\n")
            .await
            .unwrap();
        client.flush().await.unwrap();
        let response = read_wire_line(&mut client).await;
        assert_eq!(response["type"], "error");
        let message = response["message"].as_str().unwrap();
        assert!(!message.contains("wrong-token"));
        assert!(!message.contains("right-token"));
        assert!(matches!(
            server.await.unwrap(),
            Err(HandshakeError::InvalidToken)
        ));
    }

    #[tokio::test]
    async fn handshake_rejects_garbage() {
        let (addr, server) = start_server("right-token", Duration::from_secs(1), true).await;
        let mut client = TestStream::connect(addr).await.unwrap();
        client.write_all(b"not json at all\n").await.unwrap();
        client.flush().await.unwrap();
        let response = read_wire_line(&mut client).await;
        assert_eq!(response["type"], "error");
        assert!(matches!(
            server.await.unwrap(),
            Err(HandshakeError::InvalidMessage)
        ));
    }

    #[tokio::test]
    async fn handshake_times_out() {
        let (addr, server) = start_server("right-token", Duration::from_millis(50), true).await;
        let mut client = TestStream::connect(addr).await.unwrap();
        // Send nothing; the server must answer with a generic error and close.
        let response = read_wire_line(&mut client).await;
        assert_eq!(response["type"], "error");
        assert_eq!(response["message"], "handshake timed out");
        assert!(matches!(
            server.await.unwrap(),
            Err(HandshakeError::Timeout)
        ));
    }

    #[tokio::test]
    async fn handshake_rejects_when_admission_is_full() {
        let (addr, server) = start_server("right-token", Duration::from_secs(1), false).await;
        let mut client = TestStream::connect(addr).await.unwrap();
        client
            .write_all(b"{\"type\":\"hello\",\"version\":1,\"token\":\"right-token\"}\n")
            .await
            .unwrap();
        client.flush().await.unwrap();
        let response = read_wire_line(&mut client).await;
        assert_eq!(response["type"], "error");
        assert_eq!(response["message"], "too many connections");
        assert!(matches!(
            server.await.unwrap(),
            Err(HandshakeError::TooManyConnections)
        ));
    }

    #[test]
    fn constant_time_eq_checks_length_and_content() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn endpoint_file_round_trip_and_redacted_debug() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("mcp-endpoint.json");
        let file = EndpointFile {
            version: 1,
            port: 43210,
            token: "a".repeat(64),
            pid: 1234,
        };
        file.write_atomic(&path).unwrap();
        let loaded = EndpointFile::read(&path).unwrap();
        assert_eq!(loaded, file);
        let debug = format!("{file:?}");
        assert!(!debug.contains(&"a".repeat(64)));
        assert!(debug.contains("<redacted>"));

        let mut bad = file.clone();
        bad.version = 2;
        bad.write_atomic(&path).unwrap();
        assert!(EndpointFile::read(&path).is_err());

        remove_endpoint_file(&path);
        assert!(!path.exists());
        remove_endpoint_file(&path);
    }

    #[tokio::test]
    async fn handle_connection_serves_jsonrpc_after_handshake() {
        use crate::mcp::AppDispatch;
        use crate::test_support::fixture;

        let fx = fixture();
        let token = Arc::new(RwLock::new("test-token".to_string()));
        let dispatch = AppDispatch {
            app: Arc::clone(&fx.state),
            mcp: fx.mcp.clone(),
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mcp = fx.mcp.clone();
        let token_clone = Arc::clone(&token);
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (_tx, rx) = watch::channel(false);
            handle_connection(stream, token_clone, dispatch, mcp, rx).await;
        });

        let mut client = TestStream::connect(addr).await.unwrap();
        client
            .write_all(b"{\"type\":\"hello\",\"version\":1,\"token\":\"test-token\"}\n")
            .await
            .unwrap();
        client.flush().await.unwrap();
        let welcome = {
            let mut reader = BufReader::new(&mut client);
            let line = read_line_limited(&mut reader, 4096).await.unwrap().unwrap();
            serde_json::from_str::<serde_json::Value>(&line).unwrap()
        };
        assert_eq!(welcome["type"], "welcome");
        assert_eq!(welcome["version"], 1);

        client
            .write_all(
                b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2024-11-05\"}}\n",
            )
            .await
            .unwrap();
        client.flush().await.unwrap();
        let mut response_line = String::new();
        {
            let mut reader = BufReader::new(&mut client);
            reader.read_line(&mut response_line).await.unwrap();
        }
        let response: serde_json::Value = serde_json::from_str(&response_line).unwrap();
        assert_eq!(response["id"], 1);
        assert_eq!(response["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(response["result"]["serverInfo"]["name"], "nullpunkt");

        drop(client);
        let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
    }
}
