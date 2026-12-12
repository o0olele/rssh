use std::io::{self, BufRead, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

const CONTROL: &str = "mock-request ";
const STANDARD_MODEL: &str = r#"["default","standard"]"#;
const REASONING_MODEL: &str = r#"["deepseek","reasoner"]"#;
const SWITCHED_MODEL: &str = "flat-model";
const REJECTED_MODEL: &str = "rejected-model";

fn main() {
    let mut args = std::env::args().skip(1);
    let mode = args.next().expect("mock mode");
    if mode == "cwd-stderr" {
        eprint!("{}mock stderr marker", "x".repeat(80 * 1024));
        io::stderr().flush().unwrap();
    }
    let mut agent = MockAgent {
        input: io::stdin().lock(),
        output: io::stdout().lock(),
        session_id: format!("mock-{}", std::process::id()),
        next_id: 1,
        setup: Value::Null,
        endpoint: None,
        client_capabilities: Value::Null,
        model: STANDARD_MODEL.into(),
    };
    while let Some(message) = agent.read() {
        match message["method"].as_str() {
            Some("initialize") => {
                if matches!(mode.as_str(), "stall" | "legacy-sticky") {
                    let marker = args.next().expect("process ID marker path");
                    std::fs::write(marker, std::process::id().to_string()).unwrap();
                    if mode == "legacy-sticky" {
                        agent.initialize(&message, "legacy");
                    }
                    std::thread::sleep(Duration::from_secs(60));
                } else {
                    agent.initialize(&message, &mode);
                }
            }
            Some("session/new") => agent.new_session(&message, &mode),
            Some("session/set_config_option") if mode == "models" => agent.set_model(&message),
            Some("session/prompt") => agent.prompt(&message),
            Some("session/cancel") | None => (),
            Some(method) => panic!("unexpected ACP method {method}"),
        }
    }
}

struct MockAgent<R, W> {
    input: R,
    output: W,
    session_id: String,
    next_id: u64,
    setup: Value,
    endpoint: Option<Endpoint>,
    client_capabilities: Value,
    model: String,
}

impl<R: BufRead, W: Write> MockAgent<R, W> {
    fn read(&mut self) -> Option<Value> {
        let mut line = String::new();
        if self.input.read_line(&mut line).unwrap() == 0 {
            return None;
        }
        Some(serde_json::from_str(&line).expect("valid ACP body"))
    }

    fn send(&mut self, payload: Value) {
        serde_json::to_writer(&mut self.output, &payload).unwrap();
        writeln!(self.output).unwrap();
        self.output.flush().unwrap();
    }

    fn response(&mut self, request: &Value, result: Value) {
        self.send(json!({"jsonrpc": "2.0", "id": request["id"], "result": result}));
    }

    fn initialize(&mut self, request: &Value, mode: &str) {
        assert_eq!(request["params"]["protocolVersion"], 1);
        self.client_capabilities = request["params"]["clientCapabilities"].clone();
        if matches!(mode, "redacted-stderr" | "redacted-error") {
            let secret = std::env::var("RSSH_TEST_SECRET").expect("test secret configured");
            eprintln!("stderr marker {secret}");
            io::stderr().flush().unwrap();
            if mode == "redacted-error" {
                self.send(json!({
                    "jsonrpc": "2.0",
                    "id": request["id"],
                    "error": {"code": -32603, "message": format!("error marker {secret}")}
                }));
                return;
            }
        }
        let protocol_version = match mode {
            "legacy" => json!("0.0.9"),
            "future" => json!(42),
            _ => json!(1),
        };
        let http = match mode {
            "http" => json!(true),
            "invalid-capabilities" => json!("invalid"),
            _ => json!(false),
        };
        self.response(
            request,
            json!({
                "protocolVersion": protocol_version,
                "agentInfo": {"name": "rssh-mock", "version": "1.0.0"},
                "agentCapabilities": {"mcpCapabilities": {"http": http, "sse": false}}
            }),
        );
    }

    fn new_session(&mut self, request: &Value, mode: &str) {
        let params = &request["params"];
        let cwd = Path::new(params["cwd"].as_str().unwrap());
        let mut setup = json!({
            "cwd": cwd,
            "cwd_is_empty": cwd.read_dir().is_ok_and(|mut entries| entries.next().is_none()),
            "meta": params["_meta"],
            "client_capabilities": self.client_capabilities,
            "mcp_count": params["mcpServers"].as_array().unwrap().len(),
        });
        if let Some(server) = params["mcpServers"].get(0) {
            let mut endpoint = Endpoint::new(server);
            setup["url"] = json!(endpoint.url);
            setup["bearer_length"] = json!(endpoint.authorization.len() - "Bearer ".len());
            setup["mcp_initialize"] = endpoint.initialize();
            setup["before_binding"] = endpoint.post(
                "tools/call",
                Some(json!({"name": "rssh_stat", "arguments": {"path": "/notes.txt"}})),
                &Value::Null,
            );
            self.endpoint = Some(endpoint);
        }
        self.setup = setup;
        let mut created = json!({"sessionId": self.session_id});
        if mode == "models" {
            created["configOptions"] = model_config_options(&self.model, true);
        }
        self.response(request, created);
    }

    fn set_model(&mut self, request: &Value) {
        let params = &request["params"];
        assert_eq!(params["sessionId"], self.session_id);
        assert_eq!(params["configId"], "mock-models");
        let value = params["value"].as_str().unwrap();
        if value == REJECTED_MODEL {
            self.send(json!({
                "jsonrpc": "2.0",
                "id": request["id"],
                "error": {"code": -32602, "message": "mock refused the selected model"}
            }));
            return;
        }
        assert!(matches!(
            value,
            STANDARD_MODEL | REASONING_MODEL | SWITCHED_MODEL
        ));
        self.model = value.into();
        if value == SWITCHED_MODEL {
            self.send(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {"sessionId": "old-mock-session", "update": {
                    "sessionUpdate": "config_option_update",
                    "configOptions": model_config_options("stale-model", false)
                }}
            }));
        }
        self.response(
            request,
            json!({"configOptions": model_config_options(value, value != SWITCHED_MODEL)}),
        );
        if value == SWITCHED_MODEL {
            self.model = STANDARD_MODEL.into();
            self.notify(json!({
                "sessionUpdate": "config_option_update",
                "configOptions": model_config_options(&self.model, false)
            }));
        }
    }

    fn prompt(&mut self, request: &Value) {
        assert_eq!(request["params"]["sessionId"], self.session_id);
        let blocks = request["params"]["prompt"].as_array().unwrap();
        let steps = blocks
            .iter()
            .filter_map(|block| block["text"].as_str())
            .find_map(|text| text.strip_prefix(CONTROL))
            .expect("prompt contains mock instructions");
        let steps: Vec<Value> = serde_json::from_str(steps).unwrap();
        let mut results = Vec::new();
        for step in steps {
            let method = step["method"].as_str().unwrap_or_default();
            let result = match step["op"].as_str().unwrap() {
                "setup" => json!({"setup": self.setup, "prompt": blocks}),
                "model" => json!(self.model),
                "update" => {
                    self.notify(step["update"].clone());
                    continue;
                }
                "mcp" => self.endpoint.as_ref().unwrap().post(
                    method,
                    Some(step["params"].clone()),
                    &step,
                ),
                "native" => {
                    let mut params = step["params"].as_object().unwrap().clone();
                    params
                        .entry("sessionId")
                        .or_insert_with(|| json!(self.session_id));
                    if let Some(index) = step["terminal_from"].as_u64() {
                        let previous: &Value = &results[index as usize];
                        params.insert(
                            "terminalId".into(),
                            previous["result"]["terminalId"].clone(),
                        );
                    }
                    let Some(response) = self.call(method, Value::Object(params)) else {
                        self.update("agent_message_chunk", "late output after cancellation");
                        self.response(request, json!({"stopReason": "cancelled"}));
                        return;
                    };
                    response
                }
                "cancel" => {
                    self.update("agent_thought_chunk", "awaiting session/cancel");
                    let message = self.read().unwrap();
                    assert_eq!(message["method"], "session/cancel");
                    assert_eq!(message["params"]["sessionId"], self.session_id);
                    self.update("agent_message_chunk", "late output after cancellation");
                    self.response(request, json!({"stopReason": "cancelled"}));
                    return;
                }
                op => panic!("unknown mock operation {op}"),
            };
            if let Some(path) = step["result_path"].as_str() {
                std::fs::write(path, serde_json::to_vec(&result).unwrap()).unwrap();
            }
            results.push(result);
        }
        self.update(
            "agent_message_chunk",
            &serde_json::to_string(&results).unwrap(),
        );
        self.response(request, json!({"stopReason": "end_turn"}));
    }

    fn update(&mut self, update: &str, text: &str) {
        self.notify(json!({"sessionUpdate": update, "content": {"type": "text", "text": text}}));
    }

    fn notify(&mut self, update: Value) {
        self.send(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {"sessionId": self.session_id, "update": update}
        }));
    }

    fn call(&mut self, method: &str, params: Value) -> Option<Value> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let received = self.read()?;
            if received["method"] == "session/cancel" {
                assert_eq!(received["params"]["sessionId"], self.session_id);
                return None;
            }
            assert!(received["method"].is_null());
            if received["id"] == id {
                return Some(received);
            }
        }
    }
}

fn model_config_options(current_value: &str, grouped: bool) -> Value {
    let standard = json!({"value": STANDARD_MODEL, "name": "Standard"});
    let reasoning =
        json!({"value": REASONING_MODEL, "name": "Reasoner", "description": "Advanced reasoning"});
    let switched = json!({"value": SWITCHED_MODEL, "name": "Flat picker option"});
    let rejected = json!({"value": REJECTED_MODEL, "name": "Unavailable"});
    let options = if grouped {
        json!([
            {"group": "default", "name": "Default provider", "options": [standard]},
            {"group": "deepseek", "name": "DeepSeek", "options": [reasoning, switched, rejected]}
        ])
    } else {
        json!([standard, reasoning, switched, rejected])
    };
    json!([
        {"id": "mode", "name": "Mode", "category": "mode", "type": "select", "currentValue": "default", "options": []},
        {"id": "mock-models", "name": "Model", "category": "model", "type": "select", "currentValue": current_value, "options": options}
    ])
}

struct Endpoint {
    url: String,
    authorization: String,
    protocol: String,
}

impl Endpoint {
    fn new(server: &Value) -> Self {
        assert_eq!(server["type"], "http");
        let url = server["url"].as_str().unwrap().to_owned();
        assert!(url.starts_with("http://127.0.0.1:"));
        let headers = server["headers"].as_array().unwrap();
        let authorization = headers
            .iter()
            .find(|header| {
                header["name"]
                    .as_str()
                    .is_some_and(|name| name.eq_ignore_ascii_case("authorization"))
            })
            .and_then(|header| header["value"].as_str())
            .unwrap();
        assert!(authorization.starts_with("Bearer "));
        Self {
            url,
            authorization: authorization.to_owned(),
            protocol: "2025-11-25".into(),
        }
    }

    fn initialize(&mut self) -> Value {
        let reply = self.post(
            "initialize",
            Some(json!({
                "protocolVersion": self.protocol,
                "clientInfo": {"name": "mock-agent", "version": "1.0.0"},
                "capabilities": {}
            })),
            &Value::Null,
        );
        assert_eq!(reply["status"], 200, "MCP initialization: {reply}");
        self.protocol = reply["body"]["result"]["protocolVersion"]
            .as_str()
            .expect("negotiated MCP protocol version")
            .to_owned();
        let initialized = self.post("notifications/initialized", None, &Value::Null);
        assert_eq!(initialized["status"], 202, "MCP initialized: {initialized}");
        reply["body"]["result"].clone()
    }

    fn post(&self, method: &str, params: Option<Value>, controls: &Value) -> Value {
        let url = controls["alternate_url"].as_str().unwrap_or(&self.url);
        let (host, path) = url
            .strip_prefix("http://")
            .unwrap()
            .split_once('/')
            .unwrap();
        let address = host.parse::<std::net::SocketAddrV4>().unwrap();
        assert!(address.ip().is_loopback());
        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let mut envelope = json!({"jsonrpc": "2.0", "method": method});
        if let Some(params) = params {
            envelope["id"] = json!(1);
            envelope["params"] = params;
        }
        let payload = if let Some(size) = controls["oversize"].as_u64() {
            vec![b' '; size as usize]
        } else {
            serde_json::to_vec(&envelope).unwrap()
        };
        let result = write!(
            stream,
            "POST /{path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\
             Content-Type: application/json\r\nAccept: application/json, text/event-stream\r\n\
             MCP-Protocol-Version: {}\r\nContent-Length: {}\r\n",
            self.protocol,
            payload.len()
        );
        result.unwrap();
        match controls["auth"].as_str() {
            Some("missing") => (),
            Some("wrong") => write!(stream, "Authorization: Bearer invalid\r\n").unwrap(),
            _ => write!(stream, "Authorization: {}\r\n", self.authorization).unwrap(),
        }
        if let Some(origin) = controls["origin"].as_str() {
            write!(stream, "Origin: {origin}\r\n").unwrap();
        }
        write!(stream, "\r\n").unwrap();
        if controls["oversize"].is_null() {
            stream.write_all(&payload).unwrap();
        }
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        let (head, body) = response.split_once("\r\n\r\n").unwrap();
        let status = head
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<u16>()
            .unwrap();
        let body = serde_json::from_str::<Value>(body).unwrap_or_else(|_| json!(body));
        json!({"status": status, "body": body})
    }
}
