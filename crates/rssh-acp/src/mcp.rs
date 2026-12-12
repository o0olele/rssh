use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use agent_client_protocol::v1::schema as acp;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rssh_config::diagnostics::AgentDiagnosticSource;
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::AcpError;
use crate::bridge::{Bridge, TRANSPORT_REPLY_GRACE};
use crate::policy::{Policy, Turn};

pub(crate) const SERVER_NAME: &str = "rssh";
const PATH: &str = "/mcp";
const PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26"];
const MAX_HEADERS: usize = 16 * 1024;
const MAX_BODY: usize = 4 * 1024 * 1024;
const MAX_CONNECTIONS: usize = 32;
const IO_TIMEOUT: Duration = Duration::from_secs(10);
const CLOSE_GRACE: Duration = Duration::from_millis(100);

pub(crate) struct McpEndpoint {
    address: SocketAddr,
    token: Arc<str>,
    task: JoinHandle<()>,
    bridge: Arc<Bridge>,
    stop_accepting: CancellationToken,
}

impl McpEndpoint {
    pub(crate) async fn start(bridge: Arc<Bridge>) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let address = listener.local_addr()?;
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes).map_err(|err| {
            io::Error::other(format!("could not generate MCP credentials: {err}"))
        })?;
        let token: Arc<str> = URL_SAFE_NO_PAD.encode(bytes).into();
        let authority = address.to_string();
        let service = Arc::new(Service {
            origin: format!("http://{authority}"),
            authority,
            token: token.clone(),
            initialized: AtomicBool::new(false),
            bridge: bridge.clone(),
        });
        let stop_accepting = CancellationToken::new();
        let task = tokio::spawn(serve(listener, service, stop_accepting.clone()));
        Ok(Self {
            address,
            token,
            task,
            bridge,
            stop_accepting,
        })
    }

    pub(crate) fn server(&self) -> acp::McpServer {
        acp::McpServer::Http(
            acp::McpServerHttp::new(SERVER_NAME, format!("http://{}{PATH}", self.address)).headers(
                vec![acp::HttpHeader::new(
                    "Authorization",
                    format!("Bearer {}", self.token),
                )],
            ),
        )
    }

    pub(crate) fn token(&self) -> Arc<str> {
        self.token.clone()
    }
}

impl Drop for McpEndpoint {
    fn drop(&mut self) {
        if self.bridge.policy.transport_closed() {
            self.stop_accepting.cancel();
        } else {
            self.task.abort();
        }
    }
}

struct Service {
    authority: String,
    origin: String,
    token: Arc<str>,
    initialized: AtomicBool,
    bridge: Arc<Bridge>,
}

async fn serve(listener: TcpListener, service: Arc<Service>, stop_accepting: CancellationToken) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            _ = stop_accepting.cancelled() => break,
            _ = connections.join_next(), if !connections.is_empty() => {},
            accepted = listener.accept(), if connections.len() < MAX_CONNECTIONS => {
                let Ok((socket, _)) = accepted else { return };
                connections.spawn(handle_connection(socket, service.clone()));
            }
        }
    }
    drop(listener);
    let _ = timeout(TRANSPORT_REPLY_GRACE, async {
        while connections.join_next().await.is_some() {}
    })
    .await;
}

async fn handle_connection(socket: TcpStream, service: Arc<Service>) {
    let mut socket = BufReader::new(socket);
    let response = match timeout(IO_TIMEOUT, service.read_request(&mut socket)).await {
        Ok(Ok(request)) => service.rpc(request).await,
        Ok(Err(status)) => Response::empty(status),
        Err(_) => Response::empty("408 Request Timeout"),
    };
    if matches!(
        timeout(
            IO_TIMEOUT,
            response.write(socket.get_mut(), &service.bridge.policy, || {
                service
                    .bridge
                    .record_transport_closed(AgentDiagnosticSource::Mcp);
            })
        )
        .await,
        Ok(Ok(()))
    ) {
        // After half-closing the response, let the peer observe EOF even if
        // an early rejection left bytes unread on the request side.
        let mut remaining = socket.take(MAX_BODY as u64);
        let _ = timeout(
            CLOSE_GRACE,
            tokio::io::copy(&mut remaining, &mut tokio::io::sink()),
        )
        .await;
    }
}

type Status = &'static str;
const BAD_REQUEST: Status = "400 Bad Request";
const UNAUTHORIZED: Status = "401 Unauthorized";
const FORBIDDEN: Status = "403 Forbidden";
const METHOD_NOT_ALLOWED: Status = "405 Method Not Allowed";
const TOO_LARGE: Status = "413 Content Too Large";

struct Incoming {
    body: Vec<u8>,
    supported_version: bool,
    turn: Option<Turn>,
}

impl Service {
    async fn read_request(&self, socket: &mut BufReader<TcpStream>) -> Result<Incoming, Status> {
        let mut headers = Vec::new();
        let mut limited = (&mut *socket).take(MAX_HEADERS as u64);
        loop {
            let start = headers.len();
            let count = limited
                .read_until(b'\n', &mut headers)
                .await
                .map_err(|_| BAD_REQUEST)?;
            if &headers[start..] == b"\r\n" {
                break;
            }
            if limited.limit() == 0 {
                return Err("431 Request Header Fields Too Large");
            }
            if count == 0 || !headers.ends_with(b"\r\n") {
                return Err(BAD_REQUEST);
            }
        }

        let mut fields = [httparse::EMPTY_HEADER; 32];
        let mut request = httparse::Request::new(&mut fields);
        if !request
            .parse(&headers)
            .map_err(|_| BAD_REQUEST)?
            .is_complete()
            || request.version != Some(1)
        {
            return Err(BAD_REQUEST);
        }
        validate_access(
            request.headers,
            &self.origin,
            &self.authority,
            &self.token,
            self.bridge.is_active(),
        )?;
        // Capture the authorized prompt at the header boundary. A body delayed
        // until the next prompt must not inherit that prompt's authority.
        let turn = self.bridge.policy.turn(None).ok();
        if request.path != Some(PATH) {
            return Err("404 Not Found");
        }
        if request.method != Some("POST") {
            return Err(METHOD_NOT_ALLOWED);
        }
        if !header(request.headers, "Content-Type")?.is_some_and(|value| {
            value
                .split(|byte| *byte == b';')
                .next()
                .unwrap_or_default()
                .trim_ascii()
                .eq_ignore_ascii_case(b"application/json")
        }) {
            return Err("415 Unsupported Media Type");
        }

        let supported_version = header(request.headers, "MCP-Protocol-Version")?
            .is_none_or(|version| PROTOCOL_VERSIONS.iter().any(|v| v.as_bytes() == version));
        let length = header(request.headers, "Content-Length")?;
        let transfer = header(request.headers, "Transfer-Encoding")?;
        let framing = match (length, transfer) {
            (Some(length), None) => {
                let length = length_number(length, 10)?;
                BodyFraming::Fixed(length)
            }
            (None, Some(transfer)) if transfer.eq_ignore_ascii_case(b"chunked") => {
                BodyFraming::Chunked
            }
            (None, None) => return Err("411 Length Required"),
            _ => return Err(BAD_REQUEST),
        };
        if let Some(expectation) = header(request.headers, "Expect")? {
            if !expectation.eq_ignore_ascii_case(b"100-continue") {
                return Err("417 Expectation Failed");
            }
            socket
                .get_mut()
                .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
                .await
                .map_err(|_| BAD_REQUEST)?;
        }
        let body = match framing {
            BodyFraming::Fixed(length) => {
                let mut body = vec![0; length];
                socket
                    .read_exact(&mut body)
                    .await
                    .map_err(|_| BAD_REQUEST)?;
                body
            }
            BodyFraming::Chunked => read_chunks(socket).await?,
        };

        Ok(Incoming {
            body,
            supported_version,
            turn,
        })
    }

    async fn rpc(&self, request: Incoming) -> Response {
        let Ok(message) = serde_json::from_slice::<Value>(&request.body) else {
            return Response::json(BAD_REQUEST, rpc_error(Value::Null, -32700, "Parse error"));
        };
        let method = message["method"].as_str();
        let id = message.get("id");
        if message["jsonrpc"] != "2.0"
            || method.is_none()
            || id
                .is_some_and(|id| !id.is_string() && id.as_i64().is_none() && id.as_u64().is_none())
        {
            return Response::json(
                BAD_REQUEST,
                rpc_error(Value::Null, -32600, "Invalid request"),
            );
        }
        let method = method.unwrap_or_default();
        if !request.supported_version && method != "initialize" {
            return Response::empty(BAD_REQUEST);
        }
        let Some(id) = id.cloned() else {
            return Response::empty(if method.starts_with("notifications/") {
                "202 Accepted"
            } else {
                BAD_REQUEST
            });
        };

        let params = &message["params"];
        let mut response_turn = None;
        let result = match method {
            "initialize" => {
                let Some(requested) = params["protocolVersion"].as_str() else {
                    return Response::json(
                        "200 OK",
                        rpc_error(id, -32602, "Expected protocolVersion"),
                    );
                };
                let version = if PROTOCOL_VERSIONS.contains(&requested) {
                    requested
                } else {
                    PROTOCOL_VERSIONS[0]
                };
                self.initialized.store(true, Ordering::Release);
                json!({"protocolVersion":version, "capabilities":{"tools":{}},
                    "serverInfo":{"name":"RSSH","version":env!("CARGO_PKG_VERSION")}})
            }
            "ping" => json!({}),
            "tools/list" if self.initialized.load(Ordering::Acquire) => json!({"tools": tools()}),
            "tools/call" if self.initialized.load(Ordering::Acquire) => {
                let Some(name) = params["name"]
                    .as_str()
                    .filter(|name| TOOL_NAMES.contains(name))
                else {
                    return Response::json("200 OK", rpc_error(id, -32602, "Unknown tool"));
                };
                let arguments = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                if !arguments.is_object() {
                    return Response::json(
                        "200 OK",
                        rpc_error(id, -32602, "Expected arguments object"),
                    );
                }
                let call = match request.turn {
                    Some(turn) => {
                        let result = self.bridge.call_mcp(&turn, name, arguments).await;
                        response_turn = Some(turn);
                        result
                    }
                    None => Err(AcpError::Inactive),
                };
                match call {
                    Ok(result) => json!({"content": [{"type":"text", "text":result.to_string()}],
                        "structuredContent":result}),
                    Err(error) => tool_error(&self.bridge.policy.redact(&error.to_string())),
                }
            }
            "tools/list" | "tools/call" => {
                return Response::json("200 OK", rpc_error(id, -32002, "MCP is not initialized"));
            }
            _ => return Response::json("200 OK", rpc_error(id, -32601, "Method not found")),
        };
        let mut response =
            Response::json("200 OK", json!({"jsonrpc":"2.0", "id":id, "result":result}));
        response.turn = response_turn;
        response
    }
}

fn header<'a>(headers: &[httparse::Header<'a>], name: &str) -> Result<Option<&'a [u8]>, Status> {
    let mut fields = headers
        .iter()
        .filter(|field| field.name.eq_ignore_ascii_case(name));
    let value = fields.next().map(|field| field.value.trim_ascii());
    if fields.next().is_some() {
        return Err(BAD_REQUEST);
    }
    Ok(value)
}

fn validate_access(
    headers: &[httparse::Header<'_>],
    origin: &str,
    authority: &str,
    token: &str,
    active: bool,
) -> Result<(), Status> {
    if header(headers, "Origin")
        .map_err(|_| FORBIDDEN)?
        .is_some_and(|value| value != origin.as_bytes())
    {
        return Err(FORBIDDEN);
    }
    let authorized = header(headers, "Authorization")
        .map_err(|_| UNAUTHORIZED)?
        .and_then(|value| value.split_at_checked(7))
        .is_some_and(|(scheme, value)| {
            scheme.eq_ignore_ascii_case(b"Bearer ") && bool::from(value.ct_eq(token.as_bytes()))
        });
    if !active || !authorized {
        return Err(UNAUTHORIZED);
    }
    if header(headers, "Host")? != Some(authority.as_bytes()) {
        return Err(FORBIDDEN);
    }
    Ok(())
}

enum BodyFraming {
    Fixed(usize),
    Chunked,
}

fn length_number(value: &[u8], radix: u32) -> Result<usize, Status> {
    let value = std::str::from_utf8(value).map_err(|_| BAD_REQUEST)?;
    let mut length = 0;
    if value.is_empty() {
        return Err(BAD_REQUEST);
    }
    for digit in value.chars() {
        let digit = digit.to_digit(radix).ok_or(BAD_REQUEST)?;
        length = length * radix as usize + digit as usize;
        if length > MAX_BODY {
            return Err(TOO_LARGE);
        }
    }
    Ok(length)
}

async fn read_chunks(reader: &mut BufReader<TcpStream>) -> Result<Vec<u8>, Status> {
    let mut body = Vec::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        (&mut *reader)
            .take(1024)
            .read_until(b'\n', &mut line)
            .await
            .map_err(|_| BAD_REQUEST)?;
        let size = line.strip_suffix(b"\r\n").ok_or(BAD_REQUEST)?;
        let size = size.split(|byte| *byte == b';').next().unwrap_or_default();
        let length = length_number(size, 16)?;
        if length == 0 {
            // Trailers cannot change the already-validated headers or body framing.
            let mut trailers = reader.take(MAX_HEADERS as u64);
            loop {
                line.clear();
                trailers
                    .read_until(b'\n', &mut line)
                    .await
                    .map_err(|_| BAD_REQUEST)?;
                if line == b"\r\n" {
                    return Ok(body);
                }
                if !line.ends_with(b"\r\n") {
                    return Err(BAD_REQUEST);
                }
            }
        }
        let offset = body.len();
        if offset + length > MAX_BODY {
            return Err(TOO_LARGE);
        }
        body.resize(offset + length, 0);
        reader
            .read_exact(&mut body[offset..])
            .await
            .map_err(|_| BAD_REQUEST)?;
        let mut delimiter = [0; 2];
        reader
            .read_exact(&mut delimiter)
            .await
            .map_err(|_| BAD_REQUEST)?;
        if &delimiter != b"\r\n" {
            return Err(BAD_REQUEST);
        }
    }
}

struct Response {
    status: Status,
    body: Option<Value>,
    turn: Option<Turn>,
}

impl Response {
    fn empty(status: Status) -> Self {
        Self {
            status,
            body: None,
            turn: None,
        }
    }

    fn json(status: Status, body: Value) -> Self {
        Self {
            status,
            body: Some(body),
            turn: None,
        }
    }

    async fn write(
        mut self,
        socket: &mut TcpStream,
        policy: &Policy,
        record_transport_close: impl FnOnce(),
    ) -> io::Result<()> {
        let Some(turn) = self.turn.as_ref() else {
            return if policy.shutdown.is_cancelled() {
                Self::empty(UNAUTHORIZED).send(socket).await
            } else {
                self.send(socket).await
            };
        };
        let (header, body) = self.encode();
        let mut pending_header = header.as_bytes();
        let result = policy
            .run(turn, async {
                Ok(Self::send_encoded(socket, &mut pending_header, body.as_bytes()).await)
            })
            .await;
        match result {
            Ok(result) => return result,
            // Once any header bytes were sent there is no room for a different reply.
            Err(_) if pending_header.len() < header.len() => {
                return Err(io::ErrorKind::Interrupted.into());
            }
            Err(_) => {}
        }
        let denied_status = if policy.shutdown.is_cancelled() {
            UNAUTHORIZED
        } else {
            "409 Conflict"
        };
        if policy.closed_transport_for(turn) {
            record_transport_close();
            if let Some(body) = &mut self.body {
                body["result"] = tool_error(&AcpError::TransportClosed.to_string());
            }
            return self.send(socket).await;
        }
        Self::empty(denied_status).send(socket).await
    }

    async fn send(&self, socket: &mut TcpStream) -> io::Result<()> {
        let (header, body) = self.encode();
        Self::send_encoded(socket, &mut header.as_bytes(), body.as_bytes()).await
    }

    fn encode(&self) -> (String, String) {
        let content_type = if self.body.is_some() {
            "Content-Type: application/json\r\n"
        } else {
            ""
        };
        let extra = match self.status {
            UNAUTHORIZED => "WWW-Authenticate: Bearer realm=\"RSSH\"\r\n",
            METHOD_NOT_ALLOWED => "Allow: POST\r\n",
            _ => "",
        };
        let body = self.body.as_ref().map(Value::to_string).unwrap_or_default();
        let header = format!(
            "HTTP/1.1 {}\r\nConnection: close\r\nCache-Control: no-store\r\n\
            Content-Length: {}\r\n{content_type}{extra}\r\n",
            self.status,
            body.len()
        );
        (header, body)
    }

    async fn send_encoded(
        socket: &mut TcpStream,
        header: &mut &[u8],
        body: &[u8],
    ) -> io::Result<()> {
        socket.write_all_buf(header).await?;
        socket.write_all(body).await?;
        socket.shutdown().await
    }
}

fn rpc_error(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0", "id":id, "error":{"code":code, "message":message}})
}

fn tool_error(message: &str) -> Value {
    json!({"content": [{"type":"text", "text":message}], "isError":true})
}

const TOOL_NAMES: [&str; 7] = [
    "rssh_exec",
    "rssh_read_file",
    "rssh_write_file",
    "rssh_list_dir",
    "rssh_stat",
    "rssh_terminal_snapshot",
    "rssh_terminal_stage",
];

fn tools() -> [Value; 7] {
    let text = json!({"type":"string"});
    let max_bytes = json!({"type":"integer", "minimum":0, "maximum":1048576, "default":262144});
    let tool = |name: &str, description: &str, properties: Value, required: &[&str]| {
        json!({"name":name, "description":description, "inputSchema":{
            "type":"object", "properties":properties, "required":required, "additionalProperties":false
        }})
    };
    [
        tool(
            TOOL_NAMES[0],
            "Run a non-interactive command on the bound SSH host in a separate channel. \
             On failure check both stdout and stderr and show the full server error to the user. \
             Gateways may report errors on stdout. If routing requires a composite login, suggest \
             reconnecting with username/server/account or use rssh_terminal_stage followed by \
             rssh_terminal_snapshot after the user runs the command on the target.",
            json!({"command":text,"cwd":text,"max_bytes":max_bytes,
                "timeout_secs":{"type":"integer","minimum":1,"maximum":1800,"default":30}}),
            &["command"],
        ),
        tool(
            TOOL_NAMES[1],
            "Read bounded UTF-8 text from the bound SSH host. Lines start at 1.",
            json!({"path":text,"max_bytes":max_bytes,
                "start_line":{"type":"integer","minimum":1,"maximum":u32::MAX,"default":1},
                "max_lines":{"type":"integer","minimum":0,"maximum":u32::MAX}}),
            &["path"],
        ),
        tool(
            TOOL_NAMES[2],
            "Write UTF-8 text to a file on the bound SSH host.",
            json!({"path":text,"content":text,"create_parent_dirs":{"type":"boolean","default":false}}),
            &["path", "content"],
        ),
        tool(
            TOOL_NAMES[3],
            "List entries in a directory on the bound SSH host.",
            json!({"path":text,"max_entries":{"type":"integer","minimum":0,"maximum":4096,"default":256}}),
            &["path"],
        ),
        tool(
            TOOL_NAMES[4],
            "Read path metadata from the bound SSH host.",
            json!({"path":text}),
            &["path"],
        ),
        tool(
            TOOL_NAMES[5],
            "Read visible text, recent lines, or the selection from the bound terminal pane.",
            json!({"scope":{"type":"string","enum":["visible","recent","selection"]},
                "max_lines":{"type":"integer","minimum":0,"maximum":4096,"default":200}}),
            &["scope"],
        ),
        tool(
            TOOL_NAMES[6],
            "Stage a command as a preview. The user decides whether to send it.",
            json!({"command":text,"reason":text}),
            &["command"],
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_requires_the_exact_credential_and_trusted_origin() {
        const HOST: &str = "127.0.0.1:7160";
        const ORIGIN: &str = "http://127.0.0.1:7160";
        let host = httparse::Header {
            name: "Host",
            value: HOST.as_bytes(),
        };
        let valid = httparse::Header {
            name: "authorization",
            value: b"Bearer test-token",
        };
        let origin = httparse::Header {
            name: "Origin",
            value: ORIGIN.as_bytes(),
        };
        let check = |headers: &[httparse::Header<'_>], active| {
            validate_access(headers, ORIGIN, HOST, "test-token", active)
        };

        assert_eq!(check(&[host, valid], true), Ok(()));
        assert_eq!(check(&[host, valid, origin], true), Ok(()));
        assert_eq!(check(&[host], true), Err(UNAUTHORIZED));
        assert_eq!(check(&[host, valid, valid], true), Err(UNAUTHORIZED));
        assert_eq!(check(&[host, valid], false), Err(UNAUTHORIZED));

        let wrong = httparse::Header {
            value: b"Bearer test-tokeN",
            ..valid
        };
        assert_eq!(check(&[host, wrong], true), Err(UNAUTHORIZED));
        let domain = httparse::Header {
            value: b"https://invalid.example",
            ..origin
        };
        assert_eq!(check(&[host, valid, domain], true), Err(FORBIDDEN));
        assert_eq!(check(&[host, valid, origin, origin], true), Err(FORBIDDEN));
        let other_host = httparse::Header {
            value: b"invalid.example:7160",
            ..host
        };
        assert_eq!(check(&[other_host, valid], true), Err(FORBIDDEN));
    }

    #[test]
    fn request_length_parsing_is_bounded_and_unambiguous() {
        assert_eq!(length_number(b"4194304", 10), Ok(MAX_BODY));
        assert_eq!(length_number(b"4194305", 10), Err(TOO_LARGE));
        assert_eq!(length_number(b"400000", 16), Ok(MAX_BODY));
        assert_eq!(length_number(b"400001", 16), Err(TOO_LARGE));
        for invalid in [b"".as_slice(), b"-1", b"+1", b"3, 3", b" 1", b"1 "] {
            assert_eq!(length_number(invalid, 10), Err(BAD_REQUEST));
        }
    }

    #[tokio::test]
    async fn chunked_requests_preserve_content_and_reject_oversize_frames() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(address).await.unwrap();
        client
            .write_all(b"3\r\nabc\r\n3;foo=bar\r\ndef\r\n0\r\nTrailer: field\r\n\r\n400001\r\n")
            .await
            .unwrap();
        let (socket, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(socket);
        assert_eq!(read_chunks(&mut reader).await, Ok(b"abcdef".to_vec()));
        assert_eq!(read_chunks(&mut reader).await, Err(TOO_LARGE));
    }

    #[tokio::test]
    async fn a_cancelled_turn_cannot_deliver_its_http_result_to_a_later_turn() {
        use crate::{StopReason, TargetBinding};
        use rssh_config::AgentIsolationMode;

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        let (events, _receiver) = async_channel::unbounded();
        let policy = Policy::new(
            TargetBinding {
                pane_id: 1,
                generation: 1,
                ssh_session_id: "ssh-test".into(),
                host_label: "test".into(),
                host: "localhost".into(),
                port: 22,
                username: "user".into(),
            },
            AgentIsolationMode::StrictRemote,
            true,
            events,
        );
        policy.bind("agent-test".into()).unwrap();
        policy.mark_ready().unwrap();
        let old_turn = policy.start_turn().unwrap();
        let mut response = Response::json("200 OK", json!({"result":"old turn"}));
        response.turn = Some(old_turn.clone());
        policy.cancel_turn(|_| {}).unwrap();
        policy.finish_turn(&old_turn, StopReason::Cancelled);
        policy.start_turn().unwrap();

        response
            .write(&mut server, &policy, || {
                panic!("unexpected transport close")
            })
            .await
            .unwrap();
        drop(server);
        let mut received = String::new();
        client.read_to_string(&mut received).await.unwrap();
        let (header, body) = received.split_once("\r\n\r\n").unwrap();
        assert!(header.starts_with("HTTP/1.1 409 Conflict\r\n"));
        assert!(body.is_empty());
    }
}
