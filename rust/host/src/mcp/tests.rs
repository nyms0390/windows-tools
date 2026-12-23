use super::*;
use windows_tools_core::{Execution, Lease, RpcResult, Screen, Session, Target};

const TOKEN: &str = "a-token-of-at-least-thirty-two-characters";

struct Native;
impl Execution for Native {
    fn run(&self, _: serde_json::Value, _: &dyn Fn() -> bool) -> RpcResult {
        Ok(serde_json::json!({}))
    }
}
impl Session for Native {
    fn describe(&self, target: &Target, _: bool) -> serde_json::Value {
        serde_json::json!({"target": target})
    }
}
impl Screen for Native {
    fn windows(&self) -> RpcResult {
        Ok(serde_json::json!({}))
    }
    fn elements(&self, _: &dyn Fn() -> bool) -> RpcResult {
        Ok(serde_json::json!({}))
    }
}

#[test]
fn only_the_token_is_let_in() {
    let base = Target {
        host_instance: "instance".into(),
        control_epoch: 0,
    };
    let lease = Lease::new(std::time::Duration::from_secs(5));
    let tools = Arc::new(Toolset::new(
        base,
        lease,
        Box::new(Native),
        Box::new(Native),
        Box::new(Native),
    ));
    let a = Adapter::new(tools, "https://127.0.0.1:8767".into(), None, TOKEN);
    assert!(a.authenticated(TOKEN));
    assert!(!a.authenticated("another-token-of-at-least-thirty-two-chars"));
    assert!(!a.authenticated(""));
}
#[test]
fn the_tool_list_is_the_hosts_own_tools_in_order() {
    let names: Vec<_> = catalog::TOOLS
        .iter()
        .map(|tool| tool.name.to_string())
        .collect();
    assert_eq!(
        names,
        [
            "windows_describe",
            "windows_exec_run",
            "windows_file_read",
            "windows_file_write",
            "windows_screen_windows",
            "windows_screen_elements"
        ]
    );
    let schema = serde_json::to_value(&catalog::TOOLS[1].input_schema).unwrap();
    assert_eq!(schema["required"], serde_json::json!(["command"]));
}

/// One request to the served router, as bytes on a loopback socket; the reply's status code.
fn status(head: &str, body: &str) -> u16 {
    use std::io::{Read, Write};
    let base = Target {
        host_instance: "instance".into(),
        control_epoch: 0,
    };
    let lease = Lease::new(std::time::Duration::from_secs(5));
    let tools = Arc::new(Toolset::new(
        base,
        lease,
        Box::new(Native),
        Box::new(Native),
        Box::new(Native),
    ));
    let adapter = Adapter::new(tools, "https://127.0.0.1:8767".into(), None, TOKEN);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let address = listener.local_addr().unwrap();
    runtime.spawn(async move { axum::serve(listener, router(adapter)).await });
    let mut stream = std::net::TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    let request = format!(
        "{head}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).unwrap();
    let mut reply = String::new();
    let _ = stream.read_to_string(&mut reply);
    reply
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or(0)
}

const CONTROL: &str = r#"{"version":1,"id":"a","method":"control.heartbeat","target":{"hostInstance":"instance","controlEpoch":0},"args":{}}"#;
const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}"#;

#[test]
fn a_request_through_a_forwarded_port_is_let_in_by_its_token() {
    let forwarded = format!("Host: gateway.example.test:18768\r\nAuthorization: Bearer {TOKEN}");
    assert_eq!(
        status(
            &format!("POST /connector/control HTTP/1.1\r\n{forwarded}"),
            CONTROL
        ),
        200
    );
    assert_eq!(
        status(
            &format!(
                "POST /mcp HTTP/1.1\r\n{forwarded}\r\nAccept: application/json, text/event-stream\r\nMCP-Protocol-Version: 2025-11-25"
            ),
            INITIALIZE
        ),
        200
    );
}

#[test]
fn no_address_lets_in_a_request_without_the_token_or_from_a_page() {
    let installed = "Host: 127.0.0.1:8767";
    assert_eq!(
        status(
            &format!("POST /connector/control HTTP/1.1\r\n{installed}"),
            CONTROL
        ),
        401
    );
    assert_eq!(
        status(
            &format!(
                "POST /connector/control HTTP/1.1\r\n{installed}\r\nAuthorization: Bearer another-token-of-at-least-thirty-two-chars"
            ),
            CONTROL
        ),
        401
    );
    assert_eq!(
        status(
            &format!(
                "POST /connector/control HTTP/1.1\r\n{installed}\r\nAuthorization: Bearer {TOKEN}\r\nOrigin: https://page.example.test"
            ),
            CONTROL
        ),
        403
    );
}
