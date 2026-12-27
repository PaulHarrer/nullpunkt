//! `nullpunkt --mcp` stdio bridge.
//!
//! MCP clients (e.g. Claude Desktop) spawn `nullpunkt.exe --mcp`; this process is a dumb bridge
//! to the already-running Nullpunkt app over loopback TCP with token auth. It
//! never initializes the GUI and never writes diagnostics to stdout (stdout is
//! the MCP channel; diagnostics go to stderr only).
//!
//! On Windows the release executable uses `windows_subsystem = "windows"` (no
//! console window), but inherited stdio handles from the parent still work:
//! MCP clients (e.g. Claude Desktop) spawn the bridge with pipes for stdin/stdout.

use std::io::{BufRead, ErrorKind, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncWriteExt, BufReader, BufWriter};
use tokio::net::TcpStream;

use super::endpoint::{EndpointFile, LineError, MAX_LINE_BYTES, read_line_limited};

/// JSON-RPC error message returned when the app is not reachable.
pub const UNAVAILABLE_MESSAGE: &str =
    "Nullpunkt is not running or MCP is disabled. Open Nullpunkt → Settings → MCP and enable it.";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Entry point for `nullpunkt --mcp`. Returns the process exit code.
pub fn run() -> i32 {
    let Some(path) = endpoint_path() else {
        return bridge_unavailable("could not determine the Nullpunkt config directory");
    };
    let endpoint = match EndpointFile::read(&path) {
        Ok(endpoint) => endpoint,
        Err(err) => {
            let reason = match err.kind() {
                ErrorKind::NotFound => "MCP endpoint file not found (is Nullpunkt running?)",
                ErrorKind::InvalidData => "MCP endpoint file is invalid",
                _ => "could not read the MCP endpoint file",
            };
            return bridge_unavailable(reason);
        }
    };

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(_) => return bridge_unavailable("failed to start the async runtime"),
    };

    let stream = match runtime.block_on(connect_endpoint(&endpoint)) {
        Ok(stream) => stream,
        Err(reason) => {
            drop(runtime);
            return bridge_unavailable(&reason);
        }
    };
    runtime.block_on(relay_stdio(stream))
}

/// `<config_dir>/mcp-endpoint.json`.
fn endpoint_path() -> Option<PathBuf> {
    Some(crate::config_dir()?.join("mcp-endpoint.json"))
}

async fn connect_endpoint(endpoint: &EndpointFile) -> Result<TcpStream, String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], endpoint.port));
    let attempt = async {
        let mut stream = TcpStream::connect(addr)
            .await
            .map_err(|_| "could not connect to Nullpunkt".to_string())?;
        let hello = serde_json::json!({
            "type": "hello",
            "version": 1,
            "token": endpoint.token,
        })
        .to_string();
        stream
            .write_all(hello.as_bytes())
            .await
            .map_err(|_| "failed to send the handshake".to_string())?;
        stream
            .write_all(b"\n")
            .await
            .map_err(|_| "failed to send the handshake".to_string())?;
        stream
            .flush()
            .await
            .map_err(|_| "failed to send the handshake".to_string())?;

        let welcome = {
            let mut reader = BufReader::with_capacity(1024, &mut stream);
            match read_line_limited(&mut reader, 4096).await {
                Ok(Some(line)) => line,
                _ => return Err("invalid handshake response from Nullpunkt".to_string()),
            }
        };
        let value: Value = serde_json::from_str(&welcome)
            .map_err(|_| "invalid handshake response from Nullpunkt".to_string())?;
        match value.get("type").and_then(Value::as_str) {
            Some("welcome") => {
                if value.get("version").and_then(Value::as_u64) == Some(1) {
                    Ok(stream)
                } else {
                    Err("unsupported MCP bridge protocol version".to_string())
                }
            }
            Some("error") => {
                let message = value
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("handshake rejected");
                Err(format!("Nullpunkt rejected the bridge: {message}"))
            }
            _ => Err("invalid handshake response from Nullpunkt".to_string()),
        }
    };

    match tokio::time::timeout(CONNECT_TIMEOUT, attempt).await {
        Ok(result) => result,
        Err(_) => Err("timed out waiting for Nullpunkt".to_string()),
    }
}

enum RelayEnd {
    Closed,
    ProtocolError,
}

fn is_closed_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        ErrorKind::BrokenPipe
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::UnexpectedEof
            | ErrorKind::NotConnected
    )
}

async fn relay_stdio(stream: TcpStream) -> i32 {
    let (read_half, write_half) = stream.into_split();
    let mut socket_reader = BufReader::new(read_half);
    let mut socket_writer = write_half;
    let mut stdin_reader = BufReader::new(tokio::io::stdin());
    let mut stdout = BufWriter::new(tokio::io::stdout());

    let to_socket = async {
        loop {
            match read_line_limited(&mut stdin_reader, MAX_LINE_BYTES).await {
                Ok(Some(line)) => {
                    if socket_writer.write_all(line.as_bytes()).await.is_err()
                        || socket_writer.write_all(b"\n").await.is_err()
                        || socket_writer.flush().await.is_err()
                    {
                        return RelayEnd::Closed;
                    }
                }
                Ok(None) => return RelayEnd::Closed,
                Err(LineError::Io(err)) if is_closed_error(&err) => return RelayEnd::Closed,
                Err(_) => return RelayEnd::ProtocolError,
            }
        }
    };
    let to_stdout = async {
        loop {
            match read_line_limited(&mut socket_reader, MAX_LINE_BYTES).await {
                Ok(Some(line)) => {
                    if stdout.write_all(line.as_bytes()).await.is_err()
                        || stdout.write_all(b"\n").await.is_err()
                        || stdout.flush().await.is_err()
                    {
                        return RelayEnd::Closed;
                    }
                }
                Ok(None) => return RelayEnd::Closed,
                Err(LineError::Io(err)) if is_closed_error(&err) => return RelayEnd::Closed,
                Err(_) => return RelayEnd::ProtocolError,
            }
        }
    };

    let end = tokio::select! {
        end = to_socket => end,
        end = to_stdout => end,
    };
    match end {
        RelayEnd::Closed => 0,
        RelayEnd::ProtocolError => 1,
    }
}

fn bridge_unavailable(reason: &str) -> i32 {
    eprintln!("nullpunkt --mcp: {reason}");
    eprintln!("nullpunkt --mcp: {UNAVAILABLE_MESSAGE}");
    answer_first_request_with_unavailable()
}

/// Read stdin until the first JSON-RPC request that has an `id`, answer it
/// with a -32000 error so the MCP client gets a proper failure, and exit 1.
fn answer_first_request_with_unavailable() -> i32 {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            break;
        };
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(object) = value.as_object() else {
            continue;
        };
        let Some(id) = object.get("id") else {
            continue;
        };
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32000,
                "message": UNAVAILABLE_MESSAGE
            }
        });
        if serde_json::to_writer(&mut stdout, &response).is_ok()
            && stdout.write_all(b"\n").is_ok()
            && stdout.flush().is_ok()
        {
            // error is reported via JSON-RPC; nothing else to send.
        }
        return 1;
    }
    1
}
