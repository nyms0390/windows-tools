//! Another MCP server's tools, relayed: a server on newline-delimited JSON-RPC that starts on
//! first use and is ended, with everything it started, when a call is stopped or runs late.
//!
//! Its tools can be listed without starting it: the list a server gave last is kept in a file, and
//! each start lists them again and rewrites the file when they changed.
use crate::{RpcError, RpcResult, invalid};
use serde_json::{Value, json};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{
    Mutex, MutexGuard,
    mpsc::{Receiver, RecvTimeoutError},
};
use std::time::{Duration, Instant};

pub const PROTOCOL: &str = "2025-11-25";
/// How long the server may take to start and to list its tools.
const START: Duration = Duration::from_secs(30);
/// How long one call may run.
pub const CALL: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(20);

/// A started server: where requests go, its replies, and what ends it when dropped.
pub struct Started {
    pub input: Box<dyn Write + Send>,
    pub replies: Receiver<Value>,
    pub process: Box<dyn Send>,
}
pub type Start = Box<dyn Fn() -> std::io::Result<Started> + Send + Sync>;

pub struct Relay {
    prefix: &'static str,
    start: Start,
    server: Mutex<Option<Server>>,
    /// The server's own `tools/list` result, as it gave it last.
    listed: Mutex<Option<Value>>,
    saved: Option<PathBuf>,
}
impl Relay {
    pub fn new(prefix: &'static str, start: Start) -> Self {
        Self {
            prefix,
            start,
            server: Mutex::new(None),
            listed: Mutex::new(None),
            saved: None,
        }
    }
    /// Keeps the list in `path`: what it holds is listed until the server starts, and each start
    /// rewrites it when the server lists something else. A missing or unreadable file is as none.
    pub fn saved_at(mut self, path: PathBuf) -> Self {
        let read = std::fs::read(&path).ok();
        *self.listed.get_mut().unwrap() = read
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .filter(|listed| listed["tools"].is_array());
        self.saved = Some(path);
        self
    }
    pub fn owns(&self, name: &str) -> bool {
        name.starts_with(self.prefix)
    }
    /// The server's tools, each name prefixed. Without a list kept from before, listing starts the
    /// server, so the caller says when to stop, as for a call.
    pub fn tools(&self, stop: &dyn Fn() -> bool) -> Result<Vec<Value>, RpcError> {
        match self.listed() {
            Some(listed) => Ok(listed),
            None => self.refresh(stop),
        }
    }
    /// The server's tools as it lists them itself, starting it when it is not running; a server
    /// lists them each time it starts.
    pub fn refresh(&self, stop: &dyn Fn() -> bool) -> Result<Vec<Value>, RpcError> {
        drop(self.running(stop)?);
        self.listed()
            .ok_or_else(|| RpcError::unsent("protocol_error", "The tools list had no tools."))
    }
    /// Lists the tools as `refresh` does and checks that the saved file now holds them: `remember`
    /// leaves a file it cannot write as it was, which suits a host run but not one made to save it.
    pub fn save(&self, stop: &dyn Fn() -> bool) -> Result<Vec<Value>, RpcError> {
        let tools = self.refresh(stop)?;
        let path = self
            .saved
            .as_ref()
            .ok_or_else(|| RpcError::unsent("unavailable", "No file keeps the tools list."))?;
        let saved = std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
        let kept = self
            .listed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if saved.is_none() || saved != kept {
            return Err(RpcError::unsent(
                "unavailable",
                &format!("The tools list could not be saved in {}.", path.display()),
            ));
        }
        Ok(tools)
    }
    /// The tools, if listed already, by this server or one before it.
    pub fn listed(&self) -> Option<Vec<Value>> {
        let listed = self
            .listed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let tools = listed.as_ref()?["tools"].as_array()?;
        Some(
            tools
                .iter()
                .filter_map(|tool| {
                    let mut tool = tool.clone();
                    tool["name"] = json!(format!("{}{}", self.prefix, tool["name"].as_str()?));
                    Some(tool)
                })
                .collect(),
        )
    }
    /// Takes a list the server just gave, and keeps it in the file when it changed. A file that
    /// cannot be written changes only what the next host run lists before the server starts.
    fn remember(&self, listed: Value) -> Result<(), RpcError> {
        if !listed["tools"].is_array() {
            return Err(RpcError::unsent(
                "protocol_error",
                "The tools list had no tools.",
            ));
        }
        let mut kept = self
            .listed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if kept.as_ref() == Some(&listed) {
            return Ok(());
        }
        if let Some(path) = &self.saved {
            let temporary = path.with_extension("tmp");
            let bytes = serde_json::to_vec_pretty(&listed).expect("JSON");
            let _ =
                std::fs::write(&temporary, bytes).and_then(|_| std::fs::rename(&temporary, path));
        }
        *kept = Some(listed);
        Ok(())
    }
    /// Calls one tool by its prefixed name and returns the server's result as it came.
    pub fn call(&self, name: &str, args: Value, stop: &dyn Fn() -> bool) -> RpcResult {
        let original = name
            .strip_prefix(self.prefix)
            .ok_or_else(|| invalid("Unknown tool."))?;
        let params = json!({"name": original, "arguments": args});
        self.request("tools/call", params, CALL, stop)
    }
    /// A request that did not come back ends the server: what it left half done goes with it, and
    /// the next request starts it again. One the server answered with an error keeps it.
    fn request(
        &self,
        method: &str,
        params: Value,
        within: Duration,
        stop: &dyn Fn() -> bool,
    ) -> RpcResult {
        let mut server = self.running(stop)?;
        let deadline = Instant::now() + within;
        let result = server
            .as_mut()
            .unwrap()
            .request(method, params, deadline, stop);
        if result.as_ref().is_err_and(|error| {
            !matches!(error.code.as_str(), "invalid_arguments" | "server_error")
        }) {
            *server = None;
        }
        result
    }
    /// The server, started when it is not running.
    fn running(&self, stop: &dyn Fn() -> bool) -> Result<MutexGuard<'_, Option<Server>>, RpcError> {
        let mut server = self.server.lock().unwrap_or_else(|poisoned| {
            // A request that panicked may have left the server half way through it: end it, and
            // the next request starts it again.
            let mut server = poisoned.into_inner();
            *server = None;
            server
        });
        self.server.clear_poison();
        if server.is_none() {
            *server = Some(self.started(stop)?);
        }
        Ok(server)
    }
    /// Starts the server and lists its tools, which keeps the list up to date for the next start.
    fn started(&self, stop: &dyn Fn() -> bool) -> Result<Server, RpcError> {
        let started = (self.start)().map_err(|error| {
            RpcError::unsent(
                "unavailable",
                &format!("The tools could not start: {error}"),
            )
        })?;
        let mut server = Server { started, next: 0 };
        let client = json!({
            "protocolVersion": PROTOCOL,
            "capabilities": {},
            "clientInfo": {"name": "windows-tools", "version": env!("CARGO_PKG_VERSION")}
        });
        // Nothing has run yet, whatever happens during the handshake.
        let unsent = |error: RpcError| RpcError::unsent(&error.code, &error.message);
        server
            .request("initialize", client, Instant::now() + START, stop)
            .map_err(unsent)?;
        server
            .send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .map_err(unsent)?;
        let listed = server
            .request("tools/list", json!({}), Instant::now() + START, stop)
            .map_err(unsent)?;
        self.remember(listed)?;
        Ok(server)
    }
}

/// A JSON-RPC error the server answered with. Only the codes for a request it could not read or
/// take mean that nothing ran; any other error may come after the tool did part of its work.
fn refused(error: &Value) -> RpcError {
    let message = error["message"].as_str().unwrap_or("The call was refused.");
    match error["code"].as_i64() {
        Some(-32700 | -32600 | -32601 | -32602) => invalid(message),
        _ => RpcError::unknown("server_error", message),
    }
}

struct Server {
    started: Started,
    next: u64,
}
impl Server {
    fn send(&mut self, message: Value) -> Result<(), RpcError> {
        let mut line = serde_json::to_vec(&message).expect("JSON");
        line.push(b'\n');
        let input = &mut self.started.input;
        input
            .write_all(&line)
            .and_then(|_| input.flush())
            .map_err(|_| {
                RpcError::unsent(
                    "unavailable",
                    "The tools had stopped; the next call starts them again.",
                )
            })
    }
    fn request(
        &mut self,
        method: &str,
        params: Value,
        deadline: Instant,
        stop: &dyn Fn() -> bool,
    ) -> RpcResult {
        self.next += 1;
        let id = self.next;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        loop {
            if stop() {
                return Err(RpcError::unknown(
                    "cancelled",
                    "Stopped: the desktop changed hands.",
                ));
            }
            if Instant::now() >= deadline {
                return Err(RpcError::unknown(
                    "timed_out",
                    "Stopped: it did not finish in time.",
                ));
            }
            match self.started.replies.recv_timeout(POLL) {
                Ok(reply) if reply["id"] == id => {
                    if let Some(error) = reply.get("error") {
                        return Err(refused(error));
                    }
                    return Ok(reply["result"].clone());
                }
                Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(RpcError::unknown(
                        "exited",
                        "The tools stopped while it ran.",
                    ));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    };
    use std::thread;

    /// A server that answers each request after `delay`, or never for a call named "hang".
    struct Fake {
        starts: AtomicUsize,
        ended: Arc<AtomicUsize>,
    }
    struct Ends(Arc<AtomicUsize>);
    impl Drop for Ends {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    struct Pipe(mpsc::Sender<Vec<u8>>);
    impl Write for Pipe {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.send(bytes.to_vec()).map_err(std::io::Error::other)?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    fn relay() -> (Relay, Arc<Fake>) {
        let fake = Arc::new(Fake {
            starts: AtomicUsize::new(0),
            ended: Arc::new(AtomicUsize::new(0)),
        });
        let seen = fake.clone();
        let start: Start = Box::new(move || {
            seen.starts.fetch_add(1, Ordering::SeqCst);
            let (input, requests) = mpsc::channel::<Vec<u8>>();
            let (replies, received) = mpsc::channel();
            thread::spawn(move || {
                for line in requests {
                    let request: Value = serde_json::from_slice(&line).unwrap();
                    let Some(id) = request.get("id").cloned() else {
                        continue;
                    };
                    let reply = match (
                        request["method"].as_str(),
                        request["params"]["name"].as_str(),
                    ) {
                        (_, Some("hang")) => continue,
                        (_, Some("bad")) => {
                            json!({"id": id, "error": {"code": -32602, "message": "no such tool"}})
                        }
                        (_, Some("broken")) => {
                            json!({"id": id, "error": {"code": -32603, "message": "it failed"}})
                        }
                        (Some("tools/list"), _) => {
                            json!({"id": id, "result": {"tools": [{"name": "click"}]}})
                        }
                        (Some("tools/call"), _) => {
                            json!({"id": id, "result": {"content": [], "args": request["params"]["arguments"]}})
                        }
                        _ => json!({"id": id, "result": {}}),
                    };
                    let _ =
                        replies.send(json!({"jsonrpc": "2.0", "method": "notifications/message"}));
                    let _ = replies.send(reply);
                }
            });
            Ok(Started {
                input: Box::new(Pipe(input)),
                replies: received,
                process: Box::new(Ends(seen.ended.clone())),
            })
        });
        (Relay::new("browser_", start), fake)
    }

    #[test]
    fn tools_are_listed_once_under_the_prefix_and_called_by_their_own_name() {
        let (relay, fake) = relay();
        assert_eq!(relay.tools(&|| false).unwrap()[0]["name"], "browser_click");
        assert_eq!(relay.tools(&|| false).unwrap().len(), 1);
        let result = relay
            .call("browser_click", json!({"uid": "1"}), &|| false)
            .unwrap();
        assert_eq!(result["args"]["uid"], "1");
        assert_eq!(fake.starts.load(Ordering::SeqCst), 1);
        assert!(relay.owns("browser_click") && !relay.owns("windows_exec_run"));
    }

    #[test]
    fn a_refused_call_keeps_the_server_and_a_stopped_one_ends_it() {
        let (relay, fake) = relay();
        assert_eq!(
            relay
                .call("browser_bad", json!({}), &|| false)
                .unwrap_err()
                .delivery,
            "not_sent"
        );
        // An error that may follow part of the work is not reported as unsent; the server stays.
        let error = relay
            .call("browser_broken", json!({}), &|| false)
            .unwrap_err();
        assert_eq!(
            (error.code.as_str(), error.delivery.as_str()),
            ("server_error", "unknown")
        );
        assert_eq!(fake.ended.load(Ordering::SeqCst), 0);
        let stop = AtomicBool::new(false);
        let stopped = thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(100));
                stop.store(true, Ordering::SeqCst);
            });
            relay.call("browser_hang", json!({}), &|| stop.load(Ordering::SeqCst))
        });
        let error = stopped.unwrap_err();
        assert_eq!(
            (error.code.as_str(), error.delivery.as_str()),
            ("cancelled", "unknown")
        );
        assert_eq!(fake.ended.load(Ordering::SeqCst), 1);
        // The next call starts the server again.
        assert!(relay.call("browser_click", json!({}), &|| false).is_ok());
        assert_eq!(fake.starts.load(Ordering::SeqCst), 2);
    }

    /// A file of its own under the temporary folder, removed first.
    fn file(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("relay-{}-{name}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        path
    }
    fn names(tools: &[Value]) -> Vec<&str> {
        tools
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn a_kept_list_is_listed_without_starting_the_server() {
        let path = file("kept");
        std::fs::write(&path, r#"{"tools": [{"name": "navigate_page"}]}"#).unwrap();
        let (relay, fake) = relay();
        let relay = relay.saved_at(path.clone());
        assert_eq!(names(&relay.listed().unwrap()), ["browser_navigate_page"]);
        assert_eq!(
            names(&relay.tools(&|| true).unwrap()),
            ["browser_navigate_page"]
        );
        assert_eq!(fake.starts.load(Ordering::SeqCst), 0);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn each_start_lists_again_and_rewrites_a_list_that_changed() {
        let path = file("changed");
        std::fs::write(&path, r#"{"tools": [{"name": "old"}]}"#).unwrap();
        let (relay, _) = relay();
        let relay = relay.saved_at(path.clone());
        assert!(relay.call("browser_click", json!({}), &|| false).is_ok());
        assert_eq!(names(&relay.listed().unwrap()), ["browser_click"]);
        // The next host run lists what this server listed, before anything starts.
        let (again, fake) = self::relay();
        let again = again.saved_at(path.clone());
        assert_eq!(names(&again.listed().unwrap()), ["browser_click"]);
        assert_eq!(fake.starts.load(Ordering::SeqCst), 0);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn without_a_kept_list_listing_starts_the_server_once_and_keeps_its_list() {
        let path = file("none");
        let (relay, fake) = relay();
        let relay = relay.saved_at(path.clone());
        assert!(relay.listed().is_none());
        assert_eq!(names(&relay.tools(&|| false).unwrap()), ["browser_click"]);
        assert_eq!(names(&relay.tools(&|| false).unwrap()), ["browser_click"]);
        assert_eq!(fake.starts.load(Ordering::SeqCst), 1);
        let kept: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(kept["tools"][0]["name"], "click");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn saving_the_list_fails_when_the_file_cannot_be_written() {
        let path = file("saved");
        let (relay, _) = relay();
        let relay = relay.saved_at(path.clone());
        assert_eq!(names(&relay.save(&|| false).unwrap()), ["browser_click"]);
        let _ = std::fs::remove_file(&path);
        // A folder that does not exist stands for one that cannot be written.
        let unwritable = std::env::temp_dir()
            .join(format!("relay-{}-missing", std::process::id()))
            .join("tools.json");
        let (relay, _) = self::relay();
        let relay = relay.saved_at(unwritable);
        let error = relay.save(&|| false).unwrap_err();
        assert_eq!(
            (error.code.as_str(), error.delivery.as_str()),
            ("unavailable", "not_sent")
        );
        assert!(error.message.contains("could not be saved"));
        let (relay, _) = self::relay();
        assert!(relay.save(&|| false).is_err());
    }

    #[test]
    fn a_server_that_cannot_start_runs_nothing() {
        let relay = Relay::new(
            "browser_",
            Box::new(|| Err(std::io::Error::other("missing"))),
        );
        let error = relay
            .call("browser_click", json!({}), &|| false)
            .unwrap_err();
        assert_eq!(
            (error.code.as_str(), error.delivery.as_str()),
            ("unavailable", "not_sent")
        );
    }
}
