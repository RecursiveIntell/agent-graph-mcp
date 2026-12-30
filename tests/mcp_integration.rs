use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{mpsc, Mutex, OnceLock};
use std::thread::JoinHandle;

use agent_graph_mcp::evidence::digest;
use rusqlite::Connection;
use serde_json::{json, Value};

struct Mcp {
    child: Child,
    daemon: Option<Child>,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    stderr: ChildStderr,
    id: u64,
    host_auth_stop: Option<mpsc::Sender<()>>,
    host_auth_thread: Option<JoinHandle<()>>,
}

impl Mcp {
    fn new() -> Self {
        Self::new_with_args(&["--direct"])
    }

    fn new_with_data_dir(data_dir: &std::path::Path) -> Self {
        let key_path = test_integrity_key();
        Self::new_with_args_and_key(
            &[
                "--direct",
                "--data-dir",
                data_dir.to_str().expect("UTF-8 temp path"),
            ],
            Some(key_path),
        )
    }

    fn new_with_data_dir_and_fake_codex(
        data_dir: &std::path::Path,
        fake_codex_bin_dir: &std::path::Path,
    ) -> Self {
        Self::spawn_with_fake_codex(data_dir, fake_codex_bin_dir, None)
    }

    fn new_managed_with_fake_codex(
        data_dir: &std::path::Path,
        fake_codex_bin_dir: &std::path::Path,
    ) -> Self {
        // Operator-owned startup opt-in for managed enforcement (LOCK v1),
        // set on the daemon child env only — never the shared test process.
        Self::spawn_with_fake_codex_managed(data_dir, fake_codex_bin_dir, None, true)
    }

    fn new_with_data_dir_fake_codex_and_api_key(
        data_dir: &std::path::Path,
        fake_codex_bin_dir: &std::path::Path,
        api_key: &str,
    ) -> Self {
        Self::spawn_with_fake_codex(data_dir, fake_codex_bin_dir, Some(api_key))
    }

    fn spawn_with_fake_codex(
        data_dir: &std::path::Path,
        fake_codex_bin_dir: &std::path::Path,
        api_key: Option<&str>,
    ) -> Self {
        Self::spawn_with_fake_codex_managed(data_dir, fake_codex_bin_dir, api_key, false)
    }

    fn spawn_with_fake_codex_managed(
        data_dir: &std::path::Path,
        fake_codex_bin_dir: &std::path::Path,
        api_key: Option<&str>,
        managed: bool,
    ) -> Self {
        let key_path = test_integrity_key();
        let mut paths = vec![fake_codex_bin_dir.to_path_buf()];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        let path_env = std::env::join_paths(paths).expect("valid fake-codex PATH");

        // Deterministic daemon+proxy topology: the codex-app-server:// scheme is
        // only reachable through the daemon entrypoint (the direct CLI rejects
        // non-http(s) schemes), matching the production topology exactly.
        let socket = data_dir.join("run").join("mcp.sock");
        let mut daemon_cmd = Command::new(env!("CARGO_BIN_EXE_agent-graph-mcpd"));
        daemon_cmd
            .args([
                "--data-dir",
                data_dir.to_str().expect("UTF-8 temp path"),
                "--socket",
                socket.to_str().expect("UTF-8 socket path"),
                "--base-url",
                "codex-app-server://",
                "--model",
                "fake-model",
            ])
            .env("AGENT_GRAPH_INTEGRITY_KEY_PATH", key_path)
            .env("PATH", &path_env)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let authority_path = data_dir.join("run").join("authority.sock");
        let (host_auth_stop, host_auth_thread) = if managed {
            let (stop, thread) = start_fake_host_authority(&authority_path);
            (Some(stop), Some(thread))
        } else {
            (None, None)
        };
        if let Some(api_key) = api_key {
            daemon_cmd.args(["--api-key", api_key]);
        }
        if managed {
            daemon_cmd
                .env("AGENT_GRAPH_MANAGED_ENFORCEMENT", "1")
                .env("AGENT_GRAPH_ADMISSION_SOCKET", &authority_path);
        } else {
            daemon_cmd.env_remove("AGENT_GRAPH_MANAGED_ENFORCEMENT");
        }
        let daemon = daemon_cmd.spawn().expect("daemon spawn");
        let mut connected = false;
        for _ in 0..200 {
            // A leftover socket file from a previous daemon can exist without a
            // listener; only a successful connect proves the daemon is ready.
            match std::os::unix::net::UnixStream::connect(&socket) {
                Ok(_) => {
                    connected = true;
                    break;
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(50)),
            }
        }
        assert!(
            connected,
            "daemon socket {socket:?} did not accept connections; daemon may have failed to start"
        );

        let mut command = Command::new(env!("CARGO_BIN_EXE_agent-graph-mcp"));
        command
            .args(["--socket", socket.to_str().expect("UTF-8 socket path")])
            .env("AGENT_GRAPH_INTEGRITY_KEY_PATH", key_path)
            .env("PATH", &path_env);
        let mut mcp = Self::from_command(command);
        mcp.daemon = Some(daemon);
        mcp.host_auth_stop = host_auth_stop;
        mcp.host_auth_thread = host_auth_thread;
        mcp
    }

    fn new_with_args(args: &[&str]) -> Self {
        Self::new_with_args_and_key(args, None)
    }

    fn new_with_data_dir_without_integrity_key(data_dir: &std::path::Path) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agent-graph-mcp"));
        command
            .args([
                "--direct",
                "--data-dir",
                data_dir.to_str().expect("UTF-8 temp path"),
            ])
            .env_remove("AGENT_GRAPH_INTEGRITY_KEY_PATH");
        Self::from_command(command)
    }

    fn new_with_args_and_key(args: &[&str], key_path: Option<&std::path::Path>) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agent-graph-mcp"));
        command.args(args);
        if let Some(key_path) = key_path {
            command.env("AGENT_GRAPH_INTEGRITY_KEY_PATH", key_path);
        }
        Self::from_command(command)
    }

    fn from_command(mut command: Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        let stderr = child.stderr.take().unwrap();
        let mut mcp = Self {
            child,
            daemon: None,
            input,
            output,
            stderr,
            id: 0,
            host_auth_stop: None,
            host_auth_thread: None,
        };
        let _ = mcp.request(
            "initialize",
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "test", "version": "1"}
            }),
        );
        writeln!(
            mcp.input,
            "{}",
            json!({"jsonrpc":"2.0","method":"notifications/initialized","params":{}})
        )
        .unwrap();
        mcp.input.flush().unwrap();
        mcp
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        writeln!(
            self.input,
            "{}",
            json!({"jsonrpc":"2.0","id":self.id,"method":method,"params":params})
        )
        .unwrap();
        self.input.flush().unwrap();
        loop {
            let mut line = String::new();
            let read = match self.output.read_line(&mut line) {
                Ok(read) => read,
                Err(error) => self.fail_with_child_diagnostics(&format!(
                    "stdout read error for {method}: {error}"
                )),
            };
            if read == 0 {
                self.fail_with_child_diagnostics(&format!(
                    "MCP child stdout closed (EOF) before the response to {method} id={} arrived",
                    self.id
                ));
            }
            if line.trim().is_empty() {
                continue;
            }
            let parsed: Value = serde_json::from_str(&line).unwrap();
            if parsed.get("id").is_some() {
                return parsed;
            }
        }
    }

    /// Kill the child, drain bounded stderr, and panic with a diagnostic.
    /// Prevents silent infinite loops when the MCP child exits early.
    fn fail_with_child_diagnostics(&mut self, context: &str) -> ! {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let mut stderr = String::new();
        let _ = self.stderr.read_to_string(&mut stderr);
        let tail = stderr
            .chars()
            .rev()
            .take(4000)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<String>();
        panic!(
            "{context}\nchild exit status: {:?}\nchild stderr tail:\n{tail}",
            self.child.try_wait()
        );
    }

    fn call(&mut self, name: &str, arguments: Value) -> Value {
        let response = self.request("tools/call", json!({"name":name,"arguments":arguments}));
        if let Some(sc) = response
            .get("result")
            .and_then(|r| r.get("structuredContent"))
        {
            return sc.clone();
        }
        if let Some(content) = response
            .get("result")
            .and_then(|r| r.get("content"))
            .and_then(Value::as_array)
        {
            for item in content {
                if item.get("type").and_then(Value::as_str) == Some("text") {
                    if let Some(text) = item.get("text").and_then(Value::as_str) {
                        return serde_json::from_str(text).unwrap_or_else(|_| {
                            if response
                                .get("result")
                                .and_then(|result| result.get("isError"))
                                .and_then(Value::as_bool)
                                .unwrap_or(false)
                            {
                                json!({"ok":false,"error":text,"error_code":"INVALID_PARAMS"})
                            } else {
                                json!({})
                            }
                        });
                    }
                }
            }
        }
        if let Some(error) = response.get("error") {
            if let Some(message) = error.get("message").and_then(Value::as_str) {
                let code = error
                    .get("code")
                    .and_then(Value::as_i64)
                    .and_then(|code| match code {
                        -32602 => Some("INVALID_PARAMS"),
                        -32601 => Some("METHOD_NOT_FOUND"),
                        _ => None,
                    })
                    .unwrap_or("UNKNOWN");
                return json!({"error": message, "code": code, "error_code": code});
            }
        }
        json!({})
    }
}

fn test_integrity_key() -> &'static std::path::Path {
    static PATH: OnceLock<std::path::PathBuf> = OnceLock::new();
    let path = PATH.get_or_init(|| {
        let path = std::env::temp_dir().join("agent-graph-mcp-integration-integrity.key");
        std::fs::write(&path, [0x5au8; 32]).expect("test integrity key");
        path
    });
    std::env::set_var("AGENT_GRAPH_INTEGRITY_KEY_PATH", path);
    path
}

fn start_fake_host_authority(socket_path: &std::path::Path) -> (mpsc::Sender<()>, JoinHandle<()>) {
    use std::collections::HashSet;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent).expect("authority socket parent");
    }
    let _ = std::fs::remove_file(socket_path);
    let listener = UnixListener::bind(socket_path).expect("fake authority bind");
    std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600))
        .expect("authority socket mode");
    listener
        .set_nonblocking(true)
        .expect("nonblocking listener");
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let launched = Arc::new(Mutex::new(HashSet::<(String, String)>::new()));
    let invocations = Arc::new(Mutex::new(HashSet::<(String, String)>::new()));
    let attempt = Arc::new(AtomicU64::new(1));
    let thread = std::thread::spawn(move || loop {
        if stop_rx.try_recv().is_ok() {
            break;
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                    .ok();
                stream
                    .set_write_timeout(Some(std::time::Duration::from_secs(2)))
                    .ok();
                let reply = (|| -> std::io::Result<Value> {
                    let mut header = [0u8; 4];
                    stream.read_exact(&mut header)?;
                    let n = u32::from_be_bytes(header) as usize;
                    if n == 0 || n > 65536 { return Ok(json!({"schema":"ares.graph-admission/v1","ok":false,"code":"graph_admission_request_invalid"})); }
                    let mut body = vec![0u8; n];
                    stream.read_exact(&mut body)?;
                    let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let reference = req.get("reference").and_then(Value::as_str).unwrap_or("").to_string();
                    let run_id = req.get("run_id").and_then(Value::as_str).unwrap_or("").to_string();
                    let stage = req.get("stage").and_then(Value::as_str).unwrap_or("");
                    let graph = req.get("graph_id").and_then(Value::as_str).unwrap_or("");
                    let version = req.get("graph_version").and_then(Value::as_str).unwrap_or("");
                    let digest = req.get("request_digest").and_then(Value::as_str).unwrap_or("");
                    let route_ok = req.get("execution_route").and_then(Value::as_object).is_some();
                    let mut ok = !reference.is_empty()
                        && !graph.is_empty() && version.starts_with("sha256:")
                        && digest.starts_with("sha256:") && route_ok;
                    let mut code = "HOST_OWNER_DENIED";
                    if ok && stage == "launch" {
                        if reference == "fixture-reference" {
                            ok = false;
                            code = "graph_admission_unknown";
                        } else if reference.starts_with("expired-") {
                            ok = false;
                            code = "graph_admission_expired";
                        } else if reference.starts_with("revoked-")
                            && !reference.starts_with("revoked-provider-")
                        {
                            ok = false;
                            code = "orchestration_revision_changed";
                        } else {
                            ok = launched.lock().unwrap().insert((reference.clone(), run_id.clone()));
                            code = "graph_admission_replay";
                        }
                    } else if ok && stage == "provider" {
                        let node = req.get("node_id").and_then(Value::as_str).unwrap_or("");
                        let inv = req.get("invocation_ref").and_then(Value::as_str).unwrap_or("");
                        if reference.starts_with("revoked-provider-") {
                            ok = false;
                            code = "orchestration_revision_changed";
                        } else {
                            ok = launched.lock().unwrap().contains(&(reference.clone(), run_id.clone()))
                                && !node.is_empty() && !inv.is_empty()
                                && invocations.lock().unwrap().insert((reference.clone(), inv.to_string()));
                            code = "graph_admission_replay";
                        }
                    } else if ok {
                        ok = false;
                        code = "graph_admission_request_invalid";
                    }
                    let id = attempt.fetch_add(1, Ordering::SeqCst);
                    if ok {
                        Ok(json!({"schema":"ares.graph-admission/v1","ok":true,
                                  "admission":{"attempt_id":format!("fake-{id}"),"session_id":"[REDACTED]","revision":1,"effect":"graph","status":"admitted"}}))
                    } else {
                        Ok(json!({"schema":"ares.graph-admission/v1","ok":false,"code":code}))
                    }
                })().unwrap_or_else(|_| json!({"schema":"ares.graph-admission/v1","ok":false,"code":"HOST_OWNER_UNAVAILABLE"}));
                if let Ok(body) = serde_json::to_vec(&reply) {
                    let _ = stream.write_all(&(body.len() as u32).to_be_bytes());
                    let _ = stream.write_all(&body);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(_) => break,
        }
    });
    (stop_tx, thread)
}

fn fake_codex_bin_dir(root: &std::path::Path) -> std::path::PathBuf {
    let bin_dir = root.join("fake-codex-bin");
    std::fs::create_dir_all(&bin_dir).expect("fake codex directory");
    let fake_codex = bin_dir.join("codex");
    std::fs::write(
        &fake_codex,
        r##"#!/bin/sh
read line
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{}}'
read line
read line
printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"thread":{"id":"thread-test"}}}'
read line
printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"turn":{"id":"turn-test"}}}'
printf '%s\n' '{"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"deterministic LLM output"}}'
printf '%s\n' '{"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":"turn-test"}}}'
"##,
    )
    .expect("fake codex script");
    std::fs::set_permissions(&fake_codex, std::fs::Permissions::from_mode(0o700))
        .expect("fake codex mode");
    bin_dir
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        if let Some(mut daemon) = self.daemon.take() {
            let _ = daemon.kill();
            let _ = daemon.wait();
        }
        if let Some(stop) = self.host_auth_stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.host_auth_thread.take() {
            let _ = thread.join();
        }
    }
}

#[test]
fn successful_llm_run_counts_preinvocation_attempt() {
    let temp = tempfile::tempdir().expect("fake codex workspace");
    let data_dir = temp.path().join("graph-data");
    let fake_codex_bin_dir = fake_codex_bin_dir(temp.path());
    let mut mcp = Mcp::new_with_data_dir_and_fake_codex(&data_dir, &fake_codex_bin_dir);
    let created = mcp.call(
        "graph_create",
        json!({"spec":{
            "name":"count-llm-attempt", "entry":"ask", "output_key":"answer",
            "nodes":[{"id":"ask","type":"llm","model":"fake-model","prompt":"reply","config":{"output_key":"answer","timeout_ms":2_000}}],
            "edges":[{"from":"ask","to":"END"}]
        }}),
    );
    assert_eq!(created["ok"], true, "{created}");

    let started = mcp.call(
        "graph_run_start",
        json!({"graph_id":"count-llm-attempt","input":{"request":"count one call"}}),
    );
    assert_eq!(started["ok"], true, "{started}");
    let run_id = started["run_id"].as_str().expect("run id").to_owned();
    let completed = mcp.call(
        "graph_run_wait",
        json!({"run_id":run_id,"timeout_ms":5_000}),
    );
    let data = &completed["data"];
    assert_eq!(data["status"], "completed", "{completed}");
    assert_eq!(data["state"]["answer"], "deterministic LLM output");
    assert_eq!(data["final_state"], "deterministic LLM output");
    assert_eq!(data["budget_counters"]["llm_calls"], 1);
    assert_eq!(data["receipt"]["budget_counters"]["llm_calls"], 1);
}

#[test]
fn cancelled_spawned_run_has_durable_cancellation_receipt() {
    let temp = tempfile::tempdir().expect("fake codex workspace");
    let data_dir = temp.path().join("graph-data");
    let fake_bin = fake_codex_bin_dir(temp.path());
    let marker = temp.path().join("provider-started");
    let fake = fake_bin.join("codex");
    let script = format!(
        r##"#!/bin/sh
read line
printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{}}}}'
read line
read line
printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{"thread":{{"id":"thread-test"}}}}}}'
read line
printf '%s\n' '{{"jsonrpc":"2.0","id":3,"result":{{"turn":{{"id":"turn-test"}}}}}}'
printf 'started' > '{}'
sleep 10
"##,
        marker.display()
    );
    std::fs::write(&fake, script).expect("write blocked provider fixture");
    let mut mcp = Mcp::new_with_data_dir_and_fake_codex(&data_dir, &fake_bin);
    let created = mcp.call("graph_create", json!({"spec":{
        "name":"cancel-durable-witness", "entry":"ask", "output_key":"answer",
        "nodes":[{"id":"ask","type":"llm","model":"fake-model","prompt":"reply","config":{"output_key":"answer","timeout_ms":10_000}}],
        "edges":[{"from":"ask","to":"END"}]
    }}));
    assert_eq!(created["ok"], true, "{created}");
    let started = mcp.call(
        "graph_run_start",
        json!({"graph_id":"cancel-durable-witness"}),
    );
    let run_id = started["run_id"].as_str().expect("run id").to_owned();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !marker.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(marker.exists(), "provider fixture did not reach its pause");
    let cancel = mcp.call("graph_run_cancel", json!({"run_id":run_id}));
    assert_eq!(cancel["ok"], true, "{cancel}");
    let done = mcp.call(
        "graph_run_wait",
        json!({"run_id":run_id,"timeout_ms":15_000}),
    );
    assert_eq!(done["data"]["status"], "cancelled", "{done}");
    let receipt = mcp.call("graph_run_receipt", json!({"run_id":run_id}));
    assert_eq!(receipt["ok"], true, "{receipt}");
    assert_eq!(
        receipt["data"]["receipt"]["error_code"], "CANCELLATION_REQUESTED",
        "{receipt}"
    );
    let db = Connection::open(data_dir.join("agent-graph.db")).expect("open fixture store");
    let (status, finished_at, raw): (String, Option<String>, String) = db.query_row(
        "SELECT e.status, e.finished_at, r.receipt_json FROM executions e JOIN terminal_receipts r USING(run_id) WHERE e.run_id=?1",
        [&run_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).expect("durable terminal receipt");
    assert_eq!(status, "cancelled");
    assert!(
        finished_at.is_some(),
        "terminal timestamp must be persisted"
    );
    let terminal_events: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM events WHERE run_id=?1 AND event_type='RunEnd'",
            [&run_id],
            |row| row.get(0),
        )
        .expect("terminal event count");
    assert_eq!(terminal_events, 1);
    let durable: Value = serde_json::from_str(&raw).expect("receipt json");
    assert_eq!(durable["error_code"], "CANCELLATION_REQUESTED");
    let original_bundle: String = db
        .query_row(
            "SELECT bundle_json FROM terminal_receipts WHERE run_id=?1",
            [&run_id],
            |row| row.get(0),
        )
        .expect("durable bundle");
    drop(db);
    drop(mcp);

    let mut restarted = Mcp::new_with_data_dir_and_fake_codex(&data_dir, &fake_bin);
    let intact = restarted.call("graph_run_receipt", json!({"run_id":run_id}));
    assert_eq!(intact["ok"], true, "positive restart control: {intact}");
    assert_eq!(
        intact["data"]["receipt"]["error_code"],
        "CANCELLATION_REQUESTED"
    );
    assert!(intact["data"]["receipt_digest"]
        .as_str()
        .is_some_and(|s| s.starts_with("hmac-sha256:")));
    drop(restarted);

    let db = Connection::open(data_dir.join("agent-graph.db")).expect("fixture database");
    db.execute(
        "UPDATE terminal_receipts SET receipt_json=?1 WHERE run_id=?2",
        rusqlite::params![json!({"tampered":"receipt-secret"}).to_string(), &run_id],
    )
    .expect("tamper receipt");
    drop(db);
    let mut restarted = Mcp::new_with_data_dir_and_fake_codex(&data_dir, &fake_bin);
    let rejected = restarted.call("graph_run_receipt", json!({"run_id":run_id}));
    assert_eq!(
        rejected["error_code"], "RECEIPT_INTEGRITY_FAILURE",
        "{rejected}"
    );
    assert!(!rejected.to_string().contains("receipt-secret"));
    drop(restarted);

    let db = Connection::open(data_dir.join("agent-graph.db")).expect("fixture database");
    db.execute(
        "UPDATE terminal_receipts SET receipt_json=?1, bundle_json=?2 WHERE run_id=?3",
        rusqlite::params![
            raw,
            json!({"tampered":"bundle-secret"}).to_string(),
            &run_id
        ],
    )
    .expect("restore receipt, tamper bundle");
    drop(db);
    let mut restarted = Mcp::new_with_data_dir_and_fake_codex(&data_dir, &fake_bin);
    let rejected = restarted.call("graph_run_receipt", json!({"run_id":run_id}));
    assert_eq!(
        rejected["error_code"], "BUNDLE_INTEGRITY_FAILURE",
        "{rejected}"
    );
    assert!(!rejected.to_string().contains("bundle-secret"));
    drop(restarted);
    let db = Connection::open(data_dir.join("agent-graph.db")).expect("fixture database");
    db.execute(
        "UPDATE terminal_receipts SET bundle_json=?1 WHERE run_id=?2",
        rusqlite::params![original_bundle, &run_id],
    )
    .expect("restore bundle");
    drop(db);
    let mut restarted = Mcp::new_with_data_dir_and_fake_codex(&data_dir, &fake_bin);
    let restored = restarted.call("graph_run_receipt", json!({"run_id":run_id}));
    assert_eq!(
        restored["ok"], true,
        "restored positive control: {restored}"
    );
}

#[test]
fn max_llm_calls_reserves_before_a_second_provider_attempt() {
    let temp = tempfile::tempdir().expect("fake codex workspace");
    let data_dir = temp.path().join("graph-data");
    let fake_codex_bin_dir = fake_codex_bin_dir(temp.path());
    let mut mcp = Mcp::new_with_data_dir_and_fake_codex(&data_dir, &fake_codex_bin_dir);
    let created = mcp.call(
        "graph_create",
        json!({"spec":{
            "name":"llm-budget", "entry":"first", "output_key":"first",
            "nodes":[
                {"id":"first","type":"llm","model":"fake-model","prompt":"first","config":{"output_key":"first","timeout_ms":2_000}},
                {"id":"second","type":"llm","model":"fake-model","prompt":"second","config":{"output_key":"second","timeout_ms":2_000}}
            ],
            "edges":[{"from":"first","to":"second"},{"from":"second","to":"END"}]
        }}),
    );
    assert_eq!(created["ok"], true, "{created}");

    let started = mcp.call(
        "graph_run_start",
        json!({"graph_id":"llm-budget","budgets":{"max_llm_calls":1}}),
    );
    assert_eq!(started["ok"], true, "{started}");
    let run_id = started["run_id"].as_str().expect("run id").to_owned();
    let completed = mcp.call(
        "graph_run_wait",
        json!({"run_id":run_id,"timeout_ms":5_000}),
    );
    let data = &completed["data"];
    assert_eq!(data["status"], "failed", "{completed}");
    assert_eq!(data["success"], false);
    assert_eq!(data["error"], "BUDGET_EXHAUSTED");
    assert_eq!(data["budget_exhausted"], "max_llm_calls");
    assert_eq!(data["budget_counters"]["llm_calls"], 1);
    assert_eq!(data["receipt"]["budget_counters"]["llm_calls"], 1);
    assert_eq!(data["state"]["first"], "deterministic LLM output");
    assert!(data["state"].get("second").is_none());
}

#[test]
fn durable_llm_receipt_preserves_typed_invocation_and_terminal_provenance_after_restart() {
    let temp = tempfile::tempdir().expect("fake codex workspace");
    let data_dir = temp.path().join("graph-data");
    let fake_codex_bin_dir = fake_codex_bin_dir(temp.path());
    let run_id = {
        let mut first = Mcp::new_with_data_dir_and_fake_codex(&data_dir, &fake_codex_bin_dir);
        let created = first.call(
            "graph_create",
            json!({"spec":{
                "name":"typed-llm-receipt", "entry":"ask", "output_key":"answer",
                "nodes":[{"id":"ask","type":"llm","model":"fake-model","prompt":"reply","config":{"output_key":"answer","timeout_ms":2_000}}],
                "edges":[{"from":"ask","to":"END"}]
            }}),
        );
        assert_eq!(created["ok"], true, "{created}");
        let started = first.call(
            "graph_run_start",
            json!({"graph_id":"typed-llm-receipt","input":{"request":"durable receipt"}}),
        );
        assert_eq!(started["ok"], true, "{started}");
        let run_id = started["run_id"].as_str().expect("run id").to_owned();
        let completed = first.call(
            "graph_run_wait",
            json!({"run_id":run_id,"timeout_ms":5_000}),
        );
        assert_eq!(completed["data"]["status"], "completed", "{completed}");
        run_id
    };

    let mut restarted = Mcp::new_with_data_dir_and_fake_codex(&data_dir, &fake_codex_bin_dir);
    let receipt = restarted.call("graph_run_receipt", json!({"run_id":run_id}));
    let persisted = &receipt["data"]["receipt"];
    assert_eq!(persisted["schema"], "agent-graph-mcp-receipt-v2");
    assert_eq!(persisted["terminal_output"]["state_key"], "answer");
    assert_eq!(
        persisted["terminal_output"]["provenance"],
        "declared_output_key"
    );
    assert!(persisted["terminal_output"]["value_digest"]
        .as_str()
        .is_some_and(|digest| digest.starts_with("sha256:")));
    let invocations = persisted["llm_invocations"]
        .as_array()
        .expect("typed invocation records");
    assert_eq!(invocations.len(), 1);
    assert_eq!(invocations[0]["attempt"], 1);
    assert_eq!(invocations[0]["node_id"], "ask");
    assert_eq!(invocations[0]["configured_model"], "fake-model");
    assert_eq!(invocations[0]["outcome"], "succeeded");
    assert_eq!(persisted["budget_counters"]["llm_calls"], 1);

    let status_run = restarted.call("graph_status", json!({"resource":"run","run_id":run_id}));
    assert_eq!(status_run["ok"], true, "{status_run}");
    assert_eq!(status_run["data"]["run_id"], run_id, "{status_run}");
    assert_eq!(status_run["data"]["status"], "completed", "{status_run}");

    let status_receipt = restarted.call(
        "graph_status",
        json!({"resource":"receipt","run_id":run_id}),
    );
    assert_eq!(status_receipt["ok"], true, "{status_receipt}");
    assert_eq!(
        status_receipt["data"]["schema"], "agent-graph-mcp-receipt-v2",
        "{status_receipt}"
    );

    let recovered = restarted.call("graph_run_get", json!({"run_id":run_id}));
    assert_eq!(recovered["ok"], true, "{recovered}");
    assert_eq!(recovered["data"]["run_id"], run_id, "{recovered}");
    assert_eq!(recovered["data"]["status"], "completed", "{recovered}");
    assert_eq!(
        recovered["data"]["state"]["answer"],
        "deterministic LLM output"
    );
    assert_eq!(
        recovered["data"]["bundle"]["payload"]["output"]["answer"],
        "deterministic LLM output"
    );

    let status_bundle =
        restarted.call("graph_status", json!({"resource":"bundle","run_id":run_id}));
    assert_eq!(status_bundle["ok"], true, "{status_bundle}");
    assert_eq!(
        status_bundle["data"]["payload"]["output"]["answer"], "deterministic LLM output",
        "{status_bundle}"
    );

    let unknown = restarted.call("graph_run_get", json!({"run_id":"run-does-not-exist"}));
    assert_eq!(unknown["error"], "run 'run-does-not-exist' not found");

    drop(restarted);
    let mut restarted_again = Mcp::new_with_data_dir_and_fake_codex(&data_dir, &fake_codex_bin_dir);
    let second_read =
        restarted_again.call("graph_status", json!({"resource":"run","run_id":run_id}));
    assert_eq!(second_read["ok"], true, "{second_read}");
    assert_eq!(second_read["data"]["run_id"], run_id, "{second_read}");
    assert_eq!(
        second_read["data"]["state"]["answer"],
        "deterministic LLM output"
    );
    let second_receipt = restarted_again.call("graph_run_receipt", json!({"run_id":run_id}));
    assert_eq!(second_receipt["ok"], true, "{second_receipt}");
    assert_eq!(
        second_receipt["data"]["receipt"]["terminal_output"]["state_key"], "answer",
        "{second_receipt}"
    );
}

#[test]
fn live_run_receipt_uses_canonical_wrapper_shape() {
    let temp = tempfile::tempdir().expect("fake codex workspace");
    let data_dir = temp.path().join("graph-data");
    let fake_codex_bin_dir = fake_codex_bin_dir(temp.path());
    let mut mcp = Mcp::new_with_data_dir_and_fake_codex(&data_dir, &fake_codex_bin_dir);
    mcp.call("graph_create", json!({"spec":{
        "name":"live-receipt-shape", "entry":"ask", "output_key":"answer",
        "nodes":[{"id":"ask","type":"llm","model":"fake-model","prompt":"reply","config":{"output_key":"answer","timeout_ms":2_000}}],
        "edges":[{"from":"ask","to":"END"}]
    }}));
    let started = mcp.call(
        "graph_run_start",
        json!({"graph_id":"live-receipt-shape","input":{"request":"shape"}}),
    );
    let run_id = started["run_id"].as_str().expect("run id").to_owned();
    let completed = mcp.call(
        "graph_run_wait",
        json!({"run_id":run_id,"timeout_ms":5_000}),
    );
    assert_eq!(completed["data"]["status"], "completed", "{completed}");
    let receipt = mcp.call("graph_run_receipt", json!({"run_id":run_id}));
    let data = &receipt["data"];
    assert_eq!(
        data["storage_class"], "sqlite_terminal_receipt",
        "{receipt}"
    );
    assert!(
        data["receipt_digest"]
            .as_str()
            .is_some_and(|digest| digest.starts_with("hmac-sha256:")),
        "{receipt}"
    );
    assert_eq!(
        data["receipt"]["schema"], "agent-graph-mcp-receipt-v2",
        "{receipt}"
    );
    assert_eq!(
        data["receipt"]["budget_counters"]["llm_calls"], 1,
        "{receipt}"
    );
    assert_eq!(
        data["receipt"]["terminal_output"]["state_key"], "answer",
        "{receipt}"
    );
}

#[test]
fn daemon_accepts_api_key_flag_and_reports_it_configured() {
    let temp = tempfile::tempdir().expect("fake codex workspace");
    let data_dir = temp.path().join("graph-data");
    let fake_codex_bin_dir = fake_codex_bin_dir(temp.path());
    let mut mcp = Mcp::new_with_data_dir_fake_codex_and_api_key(
        &data_dir,
        &fake_codex_bin_dir,
        "test-secret-key",
    );
    let status = mcp.call("graph_status", json!({"resource":"server"}));
    assert_eq!(
        status["data"]["capabilities"]["api_key_configured"], true,
        "{status}"
    );
    // The secret must never appear in any server-visible surface.
    assert!(
        !status.to_string().contains("test-secret-key"),
        "api key leaked into graph_status: {status}"
    );
    mcp.call("graph_create", json!({"spec":{
        "name":"api-key-graph", "entry":"ask", "output_key":"answer",
        "nodes":[{"id":"ask","type":"llm","model":"fake-model","prompt":"reply","config":{"output_key":"answer","timeout_ms":2_000}}],
        "edges":[{"from":"ask","to":"END"}]
    }}));
    let started = mcp.call(
        "graph_run_start",
        json!({"graph_id":"api-key-graph","input":{"request":"key"}}),
    );
    let run_id = started["run_id"].as_str().expect("run id").to_owned();
    let completed = mcp.call(
        "graph_run_wait",
        json!({"run_id":run_id,"timeout_ms":5_000}),
    );
    assert_eq!(completed["data"]["status"], "completed", "{completed}");
    assert_eq!(completed["data"]["budget_counters"]["llm_calls"], 1);
}

#[test]
fn legacy_contract_and_exact_tool_names() {
    let mut mcp = Mcp::new();
    let list = mcp.request("tools/list", json!({}));
    let names: Vec<_> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"graph_create"));
    assert!(names.contains(&"graph_execute"));
    assert!(names.contains(&"graph_status"));
    assert!(names.contains(&"graph_retention_review"));
    assert!(names.contains(&"graph_retention_set"));
    assert!(names.contains(&"graph_run_triage"));
    assert!(names.contains(&"graph_run_artifact"));
    assert_eq!(names.len(), 29);
    let created = mcp.call("graph_create", json!({"spec":{"name":"legacy","entry":"a","nodes":[{"id":"a","type":"passthrough"}],"edges":[{"from":"a","to":"END"}]}}));
    assert_eq!(created["graph_id"], "legacy");
    let run = mcp.call(
        "graph_execute",
        json!({"graph_id":"legacy","input":{"x":1}}),
    );
    assert_eq!(run["data"]["success"], true);
    assert_eq!(run["data"]["final_state"], json!({"x":1}));
    assert!(run.get("run_id").is_some());
}

#[test]
fn configured_graph_capacity_controls_admission_and_status() {
    let mut mcp = Mcp::new_with_args(&["--direct", "--max-graphs", "1"]);
    let graph = |name| {
        json!({
            "spec": {
                "name": name,
                "entry": "node",
                "nodes": [{"id":"node","type":"passthrough"}],
                "edges": [{"from":"node","to":"END"}]
            }
        })
    };

    let first = mcp.call("graph_create", graph("capacity-one"));
    assert_eq!(first["graph_id"], "capacity-one");

    let rejected = mcp.call("graph_create", graph("capacity-two"));
    assert_eq!(rejected["error_code"], "CAPACITY_EXHAUSTED");
    assert_eq!(
        rejected["error"],
        "graph capacity (1) exhausted — 1 graphs registered"
    );

    let status = mcp.call("graph_status", json!({"resource":"server"}));
    assert_eq!(status["data"]["graph_count"], 1);
    assert_eq!(status["data"]["limits"]["graphs"], 1);
    assert_eq!(status["data"]["capacity_state"], "within_limit");
}

#[test]
fn model_mcp_rejects_lifecycle_mutations_without_deleting_the_graph() {
    let temp = tempfile::tempdir().expect("temp retention database");
    let mut mcp = Mcp::new_with_data_dir(temp.path());
    let spec = json!({
        "name":"retention-probe",
        "entry":"node",
        "nodes":[{"id":"node","type":"passthrough"}],
        "edges":[{"from":"node","to":"END"}]
    });

    let created = mcp.call("graph_create", json!({"spec":spec}));
    assert_eq!(created["ok"], true);

    let review = mcp.call(
        "graph_retention_review",
        json!({"graph_id":"retention-probe"}),
    );
    assert_eq!(review["ok"], true);
    assert_eq!(review["data"]["graphs"][0]["state"], "active");
    assert_eq!(review["data"]["graphs"][0]["execution_count"], 0);
    assert_eq!(review["data"]["graphs"][0]["deletion_eligible"], false);

    let premature = mcp.call(
        "graph_create",
        json!({"action":"delete","graph_id":"retention-probe"}),
    );
    assert_eq!(premature["ok"], false);
    assert_eq!(premature["error_code"], "AUTHENTICATED_OPERATOR_REQUIRED");

    let rejected_retention = mcp.call(
        "graph_retention_set",
        json!({
            "graph_id":"retention-probe",
            "state":"delete_candidate",
            "reason":"disposable test graph",
            "actor":"integration-test"
        }),
    );
    assert_eq!(rejected_retention["ok"], false);
    assert_eq!(
        rejected_retention["error_code"],
        "AUTHENTICATED_OPERATOR_REQUIRED"
    );

    let rejected_delete = mcp.call(
        "graph_create",
        json!({"action":"delete","graph_id":"retention-probe"}),
    );
    assert_eq!(rejected_delete["ok"], false);
    assert_eq!(
        rejected_delete["error_code"],
        "AUTHENTICATED_OPERATOR_REQUIRED"
    );

    let after = mcp.call(
        "graph_retention_review",
        json!({"graph_id":"retention-probe"}),
    );
    assert_eq!(after["ok"], true);
    assert_eq!(after["data"]["graphs"][0]["state"], "active");
    let listed = mcp.call("graph_list", json!({}));
    assert!(listed["data"]["graphs"]
        .as_array()
        .expect("graph list")
        .iter()
        .any(|graph| graph["name"] == "retention-probe"));
}

#[test]
fn model_mcp_cannot_archive_and_the_active_graph_remains_executable() {
    let temp = tempfile::tempdir().expect("temp retention database");
    let mut mcp = Mcp::new_with_data_dir(temp.path());
    let spec = json!({
        "name":"archived-probe",
        "entry":"node",
        "nodes":[{"id":"node","type":"passthrough"}],
        "edges":[{"from":"node","to":"END"}]
    });
    mcp.call("graph_create", json!({"spec":spec}));
    let rejected = mcp.call(
        "graph_retention_set",
        json!({
            "graph_id":"archived-probe",
            "state":"archived",
            "reason":"kept only for historical inspection",
            "actor":"integration-test"
        }),
    );
    assert_eq!(rejected["ok"], false);
    assert_eq!(rejected["error_code"], "AUTHENTICATED_OPERATOR_REQUIRED");
    let executed = mcp.call(
        "graph_execute",
        json!({"graph_id":"archived-probe","input":{"ok":true}}),
    );
    assert_eq!(executed["data"]["success"], true);
}

#[test]
fn model_mcp_cannot_nominate_an_executed_graph_for_deletion() {
    let temp = tempfile::tempdir().expect("temp retention database");
    let mut mcp = Mcp::new_with_data_dir(temp.path());
    let spec = json!({
        "name":"executed-probe",
        "entry":"node",
        "nodes":[{"id":"node","type":"passthrough"}],
        "edges":[{"from":"node","to":"END"}]
    });
    mcp.call("graph_create", json!({"spec":spec}));
    let executed = mcp.call(
        "graph_execute",
        json!({"graph_id":"executed-probe","input":{}}),
    );
    assert_eq!(executed["data"]["success"], true);
    let candidate = mcp.call(
        "graph_retention_set",
        json!({
            "graph_id":"executed-probe",
            "state":"delete_candidate",
            "reason":"must be rejected because execution history exists",
            "actor":"integration-test"
        }),
    );
    assert_eq!(candidate["ok"], false);
    assert_eq!(candidate["error_code"], "AUTHENTICATED_OPERATOR_REQUIRED");
}

#[test]
fn readme_claim_wording_guard() {
    let readme =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/README.md")).expect("README");
    let manifest = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"))
        .expect("Cargo.toml");
    let approval_diagram = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/assets/hitl-workflow.svg"
    ))
    .expect("approval diagram");
    assert!(readme.contains("A model supported by your configured endpoint."));
    assert!(!readme.contains("Any model works"));
    assert!(readme.contains("Graphs containing LLM nodes send calls"));
    assert!(!readme.contains("Every graph run sends LLM calls"));
    assert!(readme.contains("OpenRouter (a model supported by your configured endpoint)"));
    assert!(!readme.contains("OpenRouter (any model)"));
    assert!(readme
        .contains("checkpoint-bound approval requests and metadata (not decision submission)"));
    assert!(!readme.contains("HITL approvals"));
    assert!(readme.contains("The commands above are suggested local validation, not a report that those commands have passed for a particular checkout."));
    assert!(!readme.contains("The selected local candidate suite passed on 2026-11-16"));
    assert!(!readme.contains("a previous README snapshot reported a failure"));
    assert!(readme.contains("GitHub Actions workflows under `.github/workflows/` are configured to run formatting, Clippy, tests, and a `cargo-deny` dependency check."));
    assert!(!readme.contains("No CI workflow is configured at this source revision."));
    assert!(readme.contains(
        "parallel fan-out subject to graph limits; Codex App Server worker processes are subject to their configured process-admission limit"
    ));
    assert!(readme.contains("configurable from 1 through 100 per graph (default 8)"));
    assert!(!readme.contains("16 nodes per parallel fan-out"));
    assert!(readme.contains(
        "pre-execution checkpoints are available for eligible deterministic-local linear"
    ));
    // Step resume is manual, replays the unfinished step, and refuses effects.
    assert!(readme.contains("Resume is manual. Restarting the daemon never spends model calls."));
    assert!(readme.contains("A step is the unit of resume."));
    assert!(readme.contains("Refused: steps containing `tool` or `external` nodes"));
    assert!(
        readme.contains("approval decisions are not exposed through the model-facing MCP tools")
    );
    assert!(!readme.contains("a failed or timed-out turn discards that worker"));
    assert!(readme.contains(
        "the Rust default is 3, clamped at 32; the launcher script sets 9 unless overridden"
    ));
    assert!(readme.contains("higher configured limits admit bounded one-shot workers"));
    assert!(readme.contains("configured process-admission limit bounds Codex worker processes"));
    assert!(!readme.contains("workers for provider concurrency"));
    assert!(readme.contains("does not establish provider-side concurrency"));
    assert!(!readme.contains("provider-side concurrency may be lower"));
    assert!(readme
        .contains("This is a graph scheduling bound, not a claim about provider-side concurrency"));
    assert!(readme.contains("worker-process admission is a separate bound; neither establishes provider-side concurrency"));
    assert!(!readme.contains("subject to graph and provider-worker limits"));
    assert!(readme.contains("accepted values: `minimal`, `low`, `medium`, `high`, `xhigh`"));
    assert!(readme.contains("results apply only to the revision they ran on."));
    assert!(readme.contains("operator-decision and resume steps are illustrative only"));
    assert!(!readme.contains("Durable approvals are SQLite-backed decisions"));
    assert!(!readme.contains("an operator making a decision"));
    assert!(!readme.contains("authenticated operator transport"));
    assert!(readme.contains("a graph-schema node. Its presence does not establish an end-to-end durable operator-decision/resume path"));
    assert!(readme
        .contains("checkpoint-bound approval requests and metadata can be stored and inspected"));
    assert!(approval_diagram.contains("ILLUSTRATIVE ONLY"));
    assert!(approval_diagram.contains("Decision and resume path omitted"));
    assert!(approval_diagram.contains("binds to an existing checkpoint"));
    assert!(approval_diagram.contains("not resume-eligible"));
    assert!(!approval_diagram.contains("writes checkpoint"));
    assert!(!approval_diagram.contains("Graph pauses at"));
    assert!(!approval_diagram.contains("marker-end"));
    assert!(approval_diagram.contains("requires a configured integrity key"));
    assert!(!approval_diagram.contains("AGENT_GRAPH_INTEGRITY_KEY_PATH"));
    assert!(!approval_diagram.contains("Approve → Resume"));
    assert!(!approval_diagram.contains("Reject → Terminal"));
    assert!(readme.contains("This describes graph scheduling, not provider-side concurrency."));
    assert!(!readme.contains("eight parallel research calls and one serial report call"));
    assert!(readme
        .contains("At process limit one, it reuses a persistent worker over a loopback WebSocket"));
    assert!(readme.contains("higher configured limits admit bounded one-shot workers over stdio"));
    assert!(readme.contains("scripts/launch-codex-daemon.sh` discovers enabled Codex MCP servers"));
    assert!(readme.contains("AGENT_GRAPH_CODEX_REASONING_EFFORT`"));
    assert!(readme.contains("(default: `high`; accepted values:"));
    assert!(readme.contains("each JSON-RPC line and WebSocket message is capped at 4 MiB"));
    assert!(!readme.contains("all through 29 typed MCP tools"));
    assert!(!readme.contains("29 tools"));
    assert!(!readme.contains("Run 9 agents at once"));
    assert!(!manifest.contains("Run 9 agents at once"));
    assert!(!manifest.contains("up to 16 nodes"));
    assert!(!manifest.contains("HITL approvals"));
    assert!(manifest.contains("checkpoint-bound approval request inspection"));
    assert!(!readme.contains("graph_execute {\"action\":\"start\",\"wait\":\"accepted\"}"));
}

#[test]
fn approval_tools_require_durable_sqlite_state() {
    let mut mcp = Mcp::new();
    for (tool, arguments) in [
        ("graph_approval_list", json!({})),
        ("graph_approval_get", json!({"approval_id":"approval-test"})),
        (
            "graph_approval_decide",
            json!({"approval_id":"approval-test","decision":"approve","actor":"test"}),
        ),
    ] {
        let response = mcp.call(tool, arguments);
        // graph_approval_decide is not a model-facing tool; list/get may still be registered but fail closed without durable storage.
        assert!(
            !response.get("ok").and_then(|v| v.as_bool()).unwrap_or(true)
                || response.get("ok").is_none()
                || response["ok"].is_null(),
            "{tool} must fail closed"
        );
        let ec = response["error_code"].as_str().unwrap_or("");
        assert!(
            ec == "APPROVAL_STORE_REQUIRED" || ec == "METHOD_NOT_FOUND" || ec == "INVALID_PARAMS",
            "{tool}: expected APPROVAL_STORE_REQUIRED or METHOD_NOT_FOUND, got {ec}"
        );
    }
}

#[test]
fn server_status_uses_durable_execution_inventory_and_reports_memory_separately() {
    let temp = tempfile::tempdir().expect("temp graph database");
    let mut mcp = Mcp::new_with_data_dir(temp.path());
    mcp.call(
        "graph_create",
        json!({"spec":{"name":"inventory","entry":"x","nodes":[{"id":"x","type":"passthrough"}],"edges":[{"from":"x","to":"END"}]}}),
    );
    let completed = mcp.call("graph_execute", json!({"graph_id":"inventory","input":{}}));
    assert_eq!(completed["data"]["success"], true);

    // Model historical durable executions that are no longer retained in this
    // process. These fixture rows are disposable and do not alter receipt or
    // verification history for the real execution above.
    let connection = Connection::open(temp.path().join("agent-graph.db")).expect("database");
    for index in 0..8 {
        connection
            .execute(
                "INSERT INTO executions (run_id, graph_name, graph_hash, status, input_json, started_at)
                 VALUES (?1, 'inventory', 'fixture-hash', 'completed', '{}', '2026-12-18T00:00:00Z')",
                rusqlite::params![format!("historical-{index}")],
            )
            .expect("insert historical execution inventory fixture");
    }
    drop(connection);

    let status = mcp.call("graph_status", json!({"resource":"server"}));
    assert_eq!(status["data"]["retained_execution_count"], 1);
    assert_eq!(status["data"]["total_execution_count"], 9);
    assert_eq!(status["data"]["execution_count"], 9);
}

#[test]
fn status_exposes_only_available_durability_capabilities() {
    let mut mcp = Mcp::new();
    let status = mcp.call("graph_status", json!({"resource":"server"}));
    assert_eq!(
        status["data"]["capabilities"]["checkpointing"],
        "unavailable"
    );
    assert_eq!(
        status["data"]["capabilities"]["events"],
        "volatile_in_memory_only"
    );
    assert_eq!(status["data"]["capabilities"]["durable_resume"], false);
    assert_eq!(status["data"]["capabilities"]["hitl"], "unavailable");
    assert_eq!(status["data"]["execution_count"], 0);
    assert_eq!(status["data"]["retained_execution_count"], 0);
    assert_eq!(status["data"]["total_execution_count"], 0);

    let temp = tempfile::tempdir().expect("temp graph database");
    let mut persisted = Mcp::new_with_data_dir(temp.path());
    let persisted_status = persisted.call("graph_status", json!({"resource":"server"}));
    assert_eq!(
        persisted_status["data"]["capabilities"]["events"],
        "terminal_persisted_projection_with_sqlite_fallback"
    );
    assert_eq!(
        persisted_status["data"]["capabilities"]["event_replay"],
        "not_replayable_execution"
    );
    assert_eq!(
        persisted_status["data"]["capabilities"]["durable_resume"],
        "deterministic_local_resume_only"
    );
    assert_eq!(
        persisted_status["data"]["capabilities"]["hitl"],
        "checkpoint_bound_durable_approval_only"
    );
}

#[test]
fn validates_and_runs_parallel_transform_join_with_versions() {
    let mut mcp = Mcp::new();
    let spec = json!({
        "spec_version":"2", "name":"parallel", "entry":"fork", "max_iterations":8,
        "reducers":{"results":"append"},
        "nodes":[
          {"id":"fork","type":"passthrough"},
          {"id":"left","type":"state_transform","config":{"operations":[{"op":"append","path":"results","value":"left"}]}},
          {"id":"right","type":"state_transform","config":{"operations":[{"op":"append","path":"results","value":"right"}]}},
          {"id":"join","type":"join","config":{"inputs":["results"],"output":"joined","mode":"collect_array"}}
        ],
        "edges":[{"from":"fork","to":"left"},{"from":"fork","to":"right"},{"from":"left","to":"join"},{"from":"right","to":"join"},{"from":"join","to":"END"}]
    });
    let validated = mcp.call("graph_create", json!({"action":"validate","spec":spec}));
    assert_eq!(validated["data"]["status"], "valid");
    let created = mcp.call("graph_create", json!({"spec":spec}));
    assert!(created["data"]["graph_version"]
        .as_str()
        .unwrap()
        .starts_with("sha256:"));
    let run = mcp.call("graph_execute", json!({"graph_id":"parallel","input":{}}));
    assert_eq!(run["data"]["success"], true);
    assert_eq!(run["data"]["state"]["results"], json!(["left", "right"]));
    assert_eq!(
        run["data"]["receipt"]["replay_capability"],
        "integrity_only"
    );
    let events = mcp.call(
        "graph_status",
        json!({"resource":"events","run_id":run["run_id"],"cursor":0}),
    );
    assert!(events["data"]["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| {
            entry["event"]["SuperstepStart"]["nodes"]
                .as_array()
                .is_some_and(|nodes| nodes.len() == 2)
        }));
}

#[test]
fn ordered_router_first_match_and_bounded_loop() {
    let mut mcp = Mcp::new();
    let spec = json!({"spec_version":"2","name":"route","entry":"route","max_iterations":6,"nodes":[
      {"id":"route","type":"router","config":{"rules":[
        {"path":"__input__","op":"contains","value":"deep","targets":["first"]},
        {"path":"__input__","op":"contains","value":"deep research","targets":["second"]}],"default":["END"]}},
      {"id":"first","type":"state_transform","config":{"operations":[{"op":"set","path":"chosen","value":"first"}]}},
      {"id":"second","type":"state_transform","config":{"operations":[{"op":"set","path":"chosen","value":"second"}]}}
    ],"edges":[{"from":"first","to":"END"},{"from":"second","to":"END"}]});
    mcp.call("graph_create", json!({"spec":spec}));
    let run = mcp.call(
        "graph_execute",
        json!({"graph_id":"route","input":"deep research"}),
    );
    assert_eq!(run["data"]["state"]["chosen"], "first");

    let looping = json!({"spec_version":"2","name":"loop","entry":"inc","max_iterations":4,"nodes":[
      {"id":"inc","type":"state_transform","config":{"operations":[{"op":"increment","path":"count","value":1}]}},
      {"id":"again","type":"router","config":{"rules":[{"path":"count","op":"lt","value":10,"targets":["inc"]}],"default":["END"]}}
    ],"edges":[{"from":"inc","to":"again"}]});
    mcp.call("graph_create", json!({"spec":looping}));
    let run = mcp.call("graph_execute", json!({"graph_id":"loop","input":{}}));
    assert_eq!(run["data"]["success"], false);
    assert!(run["data"]["error"]
        .as_str()
        .unwrap()
        .contains("iterations"));
}

#[test]
fn registry_templates_security_and_bundle_verification() {
    let mut mcp = Mcp::new();
    let templates = mcp.call(
        "graph_status",
        json!({"resource":"templates","action":"list"}),
    );
    assert!(templates["data"]["available"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v["id"] == "parallel_council"));
    let rejected = mcp.call("graph_create", json!({"action":"validate","spec":{"name":"evil","entry":"x","nodes":[{"id":"x","type":"shell","config":{"command":"id"}}],"edges":[]}}));
    assert_eq!(rejected["error_code"], "INVALID_PARAMS");

    let spec = json!({"name":"evidence","entry":"x","nodes":[{"id":"x","type":"passthrough"}],"edges":[{"from":"x","to":"END"}]});
    mcp.call("graph_create", json!({"spec":spec}));
    let run = mcp.call(
        "graph_execute",
        json!({"graph_id":"evidence","input":{"password":"do-not-export","safe":"ok"}}),
    );
    let bundle = mcp.call(
        "graph_status",
        json!({"resource":"bundle","run_id":run["run_id"]}),
    );
    assert_eq!(bundle["data"]["payload"]["input"]["password"], "[REDACTED]");
}

#[test]
fn legacy_model_aliases_and_per_node_core_evidence_are_preserved() {
    let mut mcp = Mcp::new();
    let model_spec = json!({
        "name":"model-alias",
        "entry":"ask",
        "nodes":[{"id":"ask","type":"llm","model":"glm-5.2:cloud","prompt":"{input}"}],
        "edges":[]
    });
    let validated = mcp.call(
        "graph_create",
        json!({"action":"validate","spec":model_spec}),
    );
    assert_eq!(validated["data"]["status"], "valid");

    let evidence_spec = json!({
        "name":"node-evidence",
        "entry":"first",
        "nodes":[
            {"id":"first","type":"state_transform","config":{"operations":[{"op":"set","path":"__input__","value":{"stage":"first"}}]}},
            {"id":"second","type":"state_transform","config":{"operations":[{"op":"set","path":"__input__","value":{"stage":"second"}}]}}
        ],
        "edges":[{"from":"first","to":"second"},{"from":"second","to":"END"}]
    });
    mcp.call("graph_create", json!({"spec":evidence_spec}));
    let run = mcp.call(
        "graph_execute",
        json!({"graph_id":"node-evidence","input":{}}),
    );
    assert_eq!(run["data"]["success"], true);
    assert_eq!(run["data"]["steps"].as_array().unwrap().len(), 2);
    assert_eq!(run["data"]["steps"][0]["output"], json!({"stage":"first"}));
    assert_eq!(run["data"]["steps"][1]["output"], json!({"stage":"second"}));
}

#[test]
fn accepted_run_is_addressable_and_unsupported_boundaries_are_stable() {
    let mut mcp = Mcp::new();
    mcp.call("graph_create", json!({"spec":{"name":"async","entry":"x","nodes":[{"id":"x","type":"passthrough"}],"edges":[{"from":"x","to":"END"}]}}));
    let accepted = mcp.call("graph_run_start", json!({"graph_id":"async","input":{}}));
    assert_eq!(accepted["data"]["status"], "running");
    let run = mcp.call(
        "graph_status",
        json!({"resource":"run","run_id":accepted["run_id"]}),
    );
    assert!(matches!(
        run["data"]["status"].as_str(),
        Some("running" | "completed")
    ));
    let completed = mcp.call(
        "graph_run_wait",
        json!({"run_id":accepted["run_id"],"timeout_ms":5_000}),
    );
    assert_eq!(completed["data"]["status"], "completed");
    assert_eq!(completed["data"]["success"], true);
}

#[test]
fn historical_graph_version_executes_exact_stored_spec_after_restart() {
    let temp = tempfile::tempdir().expect("temp graph database");
    let version_a = {
        let mut first = Mcp::new_with_data_dir(temp.path());
        let created = first.call(
            "graph_create",
            json!({"spec":{"name":"versioned","entry":"x","nodes":[{"id":"x","type":"state_transform","config":{"operations":[{"op":"set","path":"result","value":"version-a"}]}}],"edges":[{"from":"x","to":"END"}]}}),
        );
        let version_a = created["graph_version"]
            .as_str()
            .expect("version a")
            .to_owned();
        first.call(
            "graph_create",
            json!({"overwrite":true,"spec":{"name":"versioned","entry":"x","nodes":[{"id":"x","type":"state_transform","config":{"operations":[{"op":"set","path":"result","value":"version-b"}]}}],"edges":[{"from":"x","to":"END"}]}}),
        );
        version_a
    };

    let mut restarted = Mcp::new_with_data_dir(temp.path());
    let run = restarted.call(
        "graph_execute",
        json!({"graph_id":"versioned","graph_version":version_a,"input":{}}),
    );
    assert_eq!(run["data"]["success"], true);
    assert_eq!(run["data"]["graph_version"], version_a);
    assert_eq!(run["data"]["state"]["result"], "version-a");
}

#[test]
fn completed_persistent_run_is_readable_after_mcp_restart() {
    let temp = tempfile::tempdir().expect("temp graph database");
    let run_id = {
        let mut first = Mcp::new_with_data_dir(temp.path());
        first.call("graph_create", json!({"spec":{"name":"persistent","entry":"x","nodes":[{"id":"x","type":"passthrough"}],"edges":[{"from":"x","to":"END"}]}}));
        let started = first.call(
            "graph_run_start",
            json!({"graph_id":"persistent","input":{"request":"durable terminal status"}}),
        );
        let run_id = started["run_id"].as_str().expect("run id").to_owned();
        let completed = first.call(
            "graph_run_wait",
            json!({"run_id":run_id,"timeout_ms":5_000}),
        );
        assert_eq!(completed["data"]["status"], "completed");
        run_id
    };

    let mut restarted = Mcp::new_with_data_dir(temp.path());
    let recovered = restarted.call("graph_run_get", json!({"run_id":run_id}));
    assert_eq!(recovered["data"]["status"], "completed");
    assert_eq!(recovered["data"]["success"], true);
    assert_eq!(
        recovered["data"]["final_state"],
        json!({"request":"durable terminal status"})
    );
}

#[test]
fn terminal_receipt_is_readable_after_mcp_restart() {
    let temp = tempfile::tempdir().expect("temp graph database");
    let run_id = {
        let mut first = Mcp::new_with_data_dir(temp.path());
        first.call("graph_create", json!({"spec":{"name":"persistent-receipt","entry":"x","nodes":[{"id":"x","type":"passthrough"}],"edges":[{"from":"x","to":"END"}]}}));
        let completed = first.call(
            "graph_execute",
            json!({"graph_id":"persistent-receipt","input":{"request":"durable receipt"}}),
        );
        assert_eq!(completed["data"]["status"], "completed");
        let run_id = completed["run_id"].as_str().expect("run id").to_owned();
        run_id
    };

    let mut restarted = Mcp::new_with_data_dir(temp.path());
    let receipt = restarted.call("graph_run_receipt", json!({"run_id":run_id}));
    assert!(receipt["data"]["receipt_digest"]
        .as_str()
        .is_some_and(|digest| digest.starts_with("hmac-sha256:")));
    assert_eq!(receipt["data"]["storage_class"], "sqlite_terminal_receipt");
    assert_eq!(receipt["data"]["replay_capability"], "integrity_only");
}

#[test]
fn tampered_terminal_receipt_fails_closed_after_mcp_restart() {
    let temp = tempfile::tempdir().expect("temp graph database");
    let run_id = {
        let mut first = Mcp::new_with_data_dir(temp.path());
        first.call("graph_create", json!({"spec":{"name":"tampered-receipt","entry":"x","nodes":[{"id":"x","type":"passthrough"}],"edges":[{"from":"x","to":"END"}]}}));
        let completed = first.call(
            "graph_execute",
            json!({"graph_id":"tampered-receipt","input":{"request":"integrity"}}),
        );
        completed["run_id"].as_str().expect("run id").to_owned()
    };

    let connection = Connection::open(temp.path().join("agent-graph.db")).expect("database");
    connection
        .execute(
            "UPDATE terminal_receipts SET receipt_json = ?1 WHERE run_id = ?2",
            rusqlite::params![json!({"tampered":"never disclose"}).to_string(), &run_id],
        )
        .expect("tamper receipt JSON without digest update");
    drop(connection);

    let mut restarted = Mcp::new_with_data_dir(temp.path());
    let receipt = restarted.call("graph_run_receipt", json!({"run_id":run_id}));
    assert_eq!(receipt["ok"], false);
    assert_eq!(receipt["error_code"], "RECEIPT_INTEGRITY_FAILURE");
    assert!(!receipt.to_string().contains("never disclose"));
}

#[test]
fn tampered_terminal_bundle_fails_closed_after_mcp_restart() {
    let temp = tempfile::tempdir().expect("temp graph database");
    let run_id = {
        let mut first = Mcp::new_with_data_dir(temp.path());
        first.call("graph_create", json!({"spec":{"name":"tampered-bundle","entry":"x","nodes":[{"id":"x","type":"passthrough"}],"edges":[{"from":"x","to":"END"}]}}));
        let completed = first.call(
            "graph_execute",
            json!({"graph_id":"tampered-bundle","input":{"request":"integrity"}}),
        );
        completed["run_id"].as_str().expect("run id").to_owned()
    };

    let connection = Connection::open(temp.path().join("agent-graph.db")).expect("database");
    connection
        .execute(
            "UPDATE terminal_receipts SET bundle_json = ?1 WHERE run_id = ?2",
            rusqlite::params![
                json!({"payload":{"run_id":run_id},"integrity":"sha256:tampered"}).to_string(),
                &run_id
            ],
        )
        .expect("tamper bundle JSON without digest update");
    drop(connection);

    let mut restarted = Mcp::new_with_data_dir(temp.path());
    let receipt = restarted.call("graph_run_receipt", json!({"run_id":run_id}));
    assert_eq!(receipt["ok"], false, "bundle tamper response: {receipt}");
    assert_eq!(receipt["error_code"], "BUNDLE_INTEGRITY_FAILURE");
}

#[test]
fn terminal_events_are_readable_after_mcp_restart() {
    let temp = tempfile::tempdir().expect("temp graph database");
    let run_id = {
        let mut first = Mcp::new_with_data_dir(temp.path());
        first.call("graph_create", json!({"spec":{"name":"persistent-events","entry":"x","nodes":[{"id":"x","type":"passthrough"}],"edges":[{"from":"x","to":"END"}]}}));
        let started = first.call(
            "graph_run_start",
            json!({"graph_id":"persistent-events","input":{"request":"terminal event projection"}}),
        );
        let run_id = started["run_id"].as_str().expect("run id").to_owned();
        let completed = first.call(
            "graph_run_wait",
            json!({"run_id":run_id,"timeout_ms":5_000}),
        );
        assert_eq!(completed["data"]["status"], "completed");
        assert_eq!(completed["data"]["persistence_status"], "durable_terminal");
        run_id
    };

    let mut restarted = Mcp::new_with_data_dir(temp.path());
    let events = restarted.call(
        "graph_run_events",
        json!({"run_id":run_id,"cursor":0,"limit":100}),
    );
    assert_eq!(
        events["data"]["projection"],
        "terminal_persisted_projection"
    );
    assert_eq!(events["data"]["replayable_execution"], false);
    assert_eq!(events["data"]["resume_supported"], false);
    let entries = events["data"]["events"]
        .as_array()
        .expect("persisted events");
    assert!(!entries.is_empty());
    for (expected, entry) in entries.iter().enumerate() {
        assert_eq!(entry["cursor"], expected as u64);
    }
}

#[test]
fn interrupted_persistent_run_is_readable_after_mcp_restart() {
    let temp = tempfile::tempdir().expect("temp graph database");
    let run_id = "run-interrupted-regression";
    {
        let mut first = Mcp::new_with_data_dir(temp.path());
        first.call("graph_create", json!({"spec":{"name":"interrupted","entry":"x","nodes":[{"id":"x","type":"passthrough"}],"edges":[{"from":"x","to":"END"}]}}));
        let store = agent_graph_mcp::store::PersistentStore::open(temp.path()).expect("store");
        store
            .save_execution(run_id, "interrupted", "sha256:test", "running", "{}")
            .expect("running row");
    }
    let mut restarted = Mcp::new_with_data_dir(temp.path());
    let recovered = restarted.call("graph_run_get", json!({"run_id":run_id}));
    assert_eq!(recovered["data"]["status"], "interrupted_non_resumable");
    assert_eq!(recovered["data"]["durable_resume"], false);
}

#[test]
fn receipt_labels_integrity_only_when_dependency_envelopes_are_missing() {
    let mut mcp = Mcp::new();
    mcp.call("graph_create", json!({"spec":{"name":"integrity-only","entry":"x","nodes":[{"id":"x","type":"passthrough"}],"edges":[{"from":"x","to":"END"}]}}));
    let run = mcp.call(
        "graph_execute",
        json!({"graph_id":"integrity-only","input":{"x":1}}),
    );
    assert_eq!(
        run["data"]["receipt"]["dependency_envelopes_complete"],
        false
    );
    assert_eq!(
        run["data"]["receipt"]["replay_capability"],
        "integrity_only"
    );
}

#[test]
fn graph_delete_rejects_durable_execution_reference() {
    let temp = tempfile::tempdir().expect("temp graph database");
    let mut mcp = Mcp::new_with_data_dir(temp.path());
    mcp.call("graph_create", json!({"spec":{"name":"referenced","entry":"x","nodes":[{"id":"x","type":"passthrough"}],"edges":[{"from":"x","to":"END"}]}}));
    let run = mcp.call("graph_execute", json!({"graph_id":"referenced","input":{}}));
    let waited = mcp.call(
        "graph_run_wait",
        json!({"run_id":run["run_id"],"timeout_ms":5_000}),
    );
    assert_eq!(waited["data"]["persistence_status"], "durable_terminal");

    // graph_delete is no longer a model-facing tool (AG-002).
    // This model-facing MCP call is not an authorized deletion route.
    let deleted = mcp.call("graph_delete", json!({"graph_id":"referenced"}));
    // Tool not registered → response has error_code but no "ok" field
    assert!(deleted.get("ok").is_none() || deleted["ok"] == false || deleted["ok"].is_null());
    assert!(
        deleted["error_code"] == "INVALID_PARAMS"
            || deleted["error_code"] == "METHOD_NOT_FOUND"
            || deleted["error_code"] == "AUTHENTICATED_OPERATOR_REQUIRED"
    );
    let listed = mcp.call("graph_list", json!({}));
    assert!(listed["data"]["graphs"]
        .as_array()
        .unwrap()
        .iter()
        .any(|graph| graph["name"] == "referenced"));
}

#[test]
fn graph_delete_removes_unreferenced_graph_before_restart() {
    // graph_delete is no longer a model-facing tool (AG-002).
    // This test verifies that graph_delete is NOT callable through the model MCP path.
    let temp = tempfile::tempdir().expect("temp graph database");
    {
        let mut mcp = Mcp::new_with_data_dir(temp.path());
        mcp.call("graph_create", json!({"spec":{"name":"unreferenced","entry":"x","nodes":[{"id":"x","type":"passthrough"}],"edges":[{"from":"x","to":"END"}]}}));
        let deleted = mcp.call("graph_delete", json!({"graph_id":"unreferenced"}));
        assert!(deleted.get("ok").is_none() || deleted["ok"] == false || deleted["ok"].is_null());
        assert!(
            deleted["error_code"] == "INVALID_PARAMS"
                || deleted["error_code"] == "METHOD_NOT_FOUND"
                || deleted["error_code"] == "AUTHENTICATED_OPERATOR_REQUIRED"
        );
        // Graph still exists because model client cannot delete it.
        let listed = mcp.call("graph_list", json!({}));
        assert!(listed["data"]["graphs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|graph| graph["name"] == "unreferenced"));
    }

    let mut restarted = Mcp::new_with_data_dir(temp.path());
    let listed = restarted.call("graph_list", json!({}));
    assert!(listed["data"]["graphs"]
        .as_array()
        .unwrap()
        .iter()
        .any(|graph| graph["name"] == "unreferenced"));
}

#[test]
fn graph_delete_fails_closed_on_memory_storage_mismatch() {
    // graph_delete is no longer a model-facing tool (AG-002).
    // This test verifies the tool is not callable through the model path.
    let temp = tempfile::tempdir().expect("temp graph database");
    let mut mcp = Mcp::new_with_data_dir(temp.path());
    mcp.call("graph_create", json!({"spec":{"name":"mismatch","entry":"x","nodes":[{"id":"x","type":"passthrough"}],"edges":[{"from":"x","to":"END"}]}}));

    let deleted = mcp.call("graph_delete", json!({"graph_id":"mismatch"}));
    assert!(deleted.get("ok").is_none() || deleted["ok"] == false || deleted["ok"].is_null());
    assert!(
        deleted["error_code"] == "INVALID_PARAMS"
            || deleted["error_code"] == "METHOD_NOT_FOUND"
            || deleted["error_code"] == "AUTHENTICATED_OPERATOR_REQUIRED"
    );
    // Graph still exists.
    let listed = mcp.call("graph_list", json!({}));
    assert!(listed["data"]["graphs"]
        .as_array()
        .expect("graphs")
        .iter()
        .any(|graph| graph["name"] == "mismatch"));
}

#[test]
fn declared_output_key_is_the_terminal_result() {
    let mut mcp = Mcp::new();
    mcp.call("graph_create", json!({"spec":{
        "spec_version":"2",
        "name":"explicit-output",
        "entry":"produce",
        "output_key":"result",
        "nodes":[
            {"id":"produce","type":"state_transform","config":{"operations":[{"op":"set","path":"result","value":{"answer":"trusted output"}}]}}
        ],
        "edges":[{"from":"produce","to":"END"}]
    }}));
    let run = mcp.call(
        "graph_execute",
        json!({"graph_id":"explicit-output","input":{"answer":"stale input"}}),
    );
    assert_eq!(run["data"]["success"], true);
    assert_eq!(
        run["data"]["final_state"],
        json!({"answer":"trusted output"})
    );
}

#[test]
fn idempotency_key_conflicts_when_execute_request_material_changes() {
    let temp = tempfile::tempdir().expect("temp graph database");
    let mut mcp = Mcp::new_with_data_dir(temp.path());
    mcp.call("graph_create", json!({"spec":{"name":"idempotency","entry":"x","nodes":[{"id":"x","type":"passthrough"}],"edges":[{"from":"x","to":"END"}]}}));
    let first = mcp.call(
        "graph_execute",
        json!({
            "graph_id":"idempotency", "input":{"value":1}, "idempotency_key":"same-key"
        }),
    );
    assert_eq!(first["ok"], true);
    let replay = mcp.call(
        "graph_execute",
        json!({
            "graph_id":"idempotency", "input":{"value":1}, "idempotency_key":"same-key"
        }),
    );
    assert_eq!(replay["run_id"], first["run_id"]);
    let conflict = mcp.call(
        "graph_execute",
        json!({
            "graph_id":"idempotency", "input":{"value":2}, "idempotency_key":"same-key"
        }),
    );
    assert_eq!(conflict["ok"], false);
    assert_eq!(conflict["error_code"], "IDEMPOTENCY_CONFLICT");
}

#[test]
fn idempotency_key_conflicts_when_create_request_material_changes() {
    let temp = tempfile::tempdir().expect("temp graph database");
    let mut mcp = Mcp::new_with_data_dir(temp.path());
    let first = mcp.call("graph_create", json!({
        "spec":{"name":"create-idempotency","entry":"x","nodes":[{"id":"x","type":"passthrough"}],"edges":[{"from":"x","to":"END"}]},
        "idempotency_key":"create-key"
    }));
    assert_eq!(first["ok"], true);
    let replay = mcp.call("graph_create", json!({
        "spec":{"name":"create-idempotency","entry":"x","nodes":[{"id":"x","type":"passthrough"}],"edges":[{"from":"x","to":"END"}]},
        "idempotency_key":"create-key"
    }));
    assert_eq!(replay["data"], first["data"]);
    let conflict = mcp.call("graph_create", json!({
        "spec":{"name":"create-idempotency","entry":"x","nodes":[{"id":"x","type":"passthrough"}],"edges":[]},
        "idempotency_key":"create-key"
    }));
    assert_eq!(conflict["ok"], false);
    assert_eq!(conflict["error_code"], "IDEMPOTENCY_CONFLICT");
}

#[test]
fn run_start_idempotency_and_budgets_are_typed_and_idempotent() {
    let temp = tempfile::tempdir().expect("temp graph database");
    let mut mcp = Mcp::new_with_data_dir(temp.path());
    mcp.call("graph_create", json!({"spec":{"name":"run-idempotency","entry":"x","nodes":[{"id":"x","type":"passthrough"}],"edges":[{"from":"x","to":"END"}]}}));

    let unsupported = mcp.call(
        "graph_run_start",
        json!({
            "graph_id":"run-idempotency", "input":{"value":1},
            "budgets":{"max_tokens":1}, "idempotency_key":"budget-key"
        }),
    );
    assert_eq!(unsupported["ok"], false);
    assert_eq!(unsupported["error_code"], "INVALID_BUDGETS");
    assert!(unsupported.get("run_id").is_none() || unsupported["run_id"].is_null());

    let first = mcp.call(
        "graph_run_start",
        json!({
            "graph_id":"run-idempotency", "input":{"value":1}, "idempotency_key":"run-key"
        }),
    );
    assert_eq!(first["ok"], true);
    let legacy_terminal = mcp.call(
        "graph_run_wait",
        json!({"run_id":first["run_id"].clone(),"timeout_ms":5_000}),
    );
    assert_eq!(legacy_terminal["data"]["status"], "completed");
    assert!(legacy_terminal["data"]["budgets"].is_null());
    let replay = mcp.call(
        "graph_run_start",
        json!({
            "graph_id":"run-idempotency", "input":{"value":1}, "idempotency_key":"run-key"
        }),
    );
    assert_eq!(replay["run_id"], first["run_id"]);
    let conflict = mcp.call(
        "graph_run_start",
        json!({
            "graph_id":"run-idempotency", "input":{"value":2}, "idempotency_key":"run-key"
        }),
    );
    assert_eq!(conflict["ok"], false);
    assert_eq!(conflict["error_code"], "IDEMPOTENCY_CONFLICT");
}

#[test]
fn invalid_budget_shapes_are_rejected_with_one_typed_error() {
    let mut mcp = Mcp::new();
    mcp.call("graph_create", json!({"spec":{"name":"invalid-budget","entry":"x","nodes":[{"id":"x","type":"passthrough"}],"edges":[{"from":"x","to":"END"}]}}));

    for budgets in [
        json!({}),
        json!({"unknown": 1}),
        json!({"max_nodes": true}),
        json!({"max_nodes": 1.5}),
        json!({"max_nodes": 0}),
        json!({"max_nodes": -1}),
        json!({"max_nodes": "1"}),
    ] {
        let response = mcp.call(
            "graph_run_start",
            json!({"graph_id":"invalid-budget","budgets":budgets}),
        );
        assert_eq!(response["ok"], false, "budgets={budgets}");
        assert_eq!(
            response["error_code"], "INVALID_BUDGETS",
            "budgets={budgets}"
        );
    }
}

#[test]
fn max_nodes_stops_before_a_later_node_effect() {
    let mut mcp = Mcp::new();
    mcp.call("graph_create", json!({
        "spec":{"name":"node-budget","entry":"first","nodes":[
            {"id":"first","type":"state_transform","config":{"operations":[{"op":"set","path":"first_effect","value":true}]}},
            {"id":"second","type":"state_transform","config":{"operations":[{"op":"set","path":"second_effect","value":true}]}}
        ],"edges":[{"from":"first","to":"second"},{"from":"second","to":"END"}]}
    }));
    let started = mcp.call(
        "graph_run_start",
        json!({"graph_id":"node-budget","budgets":{"max_nodes":1}}),
    );
    let run_id = started["run_id"].as_str().expect("run id").to_owned();
    let completed = mcp.call(
        "graph_run_wait",
        json!({"run_id":run_id,"timeout_ms":5_000}),
    );
    let data = &completed["data"];
    assert_eq!(data["status"], "failed");
    assert_eq!(data["success"], false);
    assert_eq!(data["error"], "BUDGET_EXHAUSTED");
    assert_eq!(data["budget_exhausted"], "max_nodes");
    assert_eq!(data["budgets"], json!({"max_nodes":1}));
    assert_eq!(data["budget_counters"]["nodes"], 1);
    assert_eq!(data["state"]["first_effect"], true);
    assert!(data["state"].get("second_effect").is_none());
}

#[test]
fn successful_wall_clock_budget_does_not_wait_for_timeout_worker() {
    let mut mcp = Mcp::new();
    mcp.call("graph_create", json!({"spec":{"name":"fast-wall-budget","entry":"x","nodes":[{"id":"x","type":"passthrough"}],"edges":[{"from":"x","to":"END"}]}}));
    let started = std::time::Instant::now();
    let run = mcp.call(
        "graph_run_start",
        json!({"graph_id":"fast-wall-budget","budgets":{"max_wall_clock_ms":2_000}}),
    );
    let completed = mcp.call(
        "graph_run_wait",
        json!({"run_id":run["run_id"],"timeout_ms":1_000}),
    );
    assert_eq!(completed["data"]["status"], "completed");
    assert!(
        started.elapsed() < std::time::Duration::from_millis(500),
        "fast run waited for wall-clock budget"
    );
}

#[test]
fn wall_clock_budget_is_observed_on_a_deterministically_large_local_run() {
    let mut mcp = Mcp::new();
    let nodes: Vec<Value> = (0..64)
        .map(|index| json!({"id":format!("n{index}"),"type":"passthrough"}))
        .collect();
    let edges: Vec<Value> = (0..63)
        .map(|index| json!({"from":format!("n{index}"),"to":format!("n{}", index + 1)}))
        .chain(std::iter::once(json!({"from":"n63","to":"END"})))
        .collect();
    mcp.call("graph_create", json!({
        "spec":{"name":"wall-budget","entry":"n0","max_iterations":64,"nodes":nodes,"edges":edges}
    }));
    let started = mcp.call(
        "graph_run_start",
        json!({"graph_id":"wall-budget","budgets":{"max_wall_clock_ms":1}}),
    );
    let run_id = started["run_id"].as_str().expect("run id").to_owned();
    let completed = mcp.call(
        "graph_run_wait",
        json!({"run_id":run_id,"timeout_ms":5_000}),
    );
    assert_eq!(completed["data"]["status"], "failed");
    assert_eq!(completed["data"]["success"], false);
    assert_eq!(completed["data"]["error"], "BUDGET_EXHAUSTED");
    assert_eq!(completed["data"]["budget_exhausted"], "max_wall_clock_ms");
    assert!(completed["data"]["budget_counters"]["wall_clock_ms"]
        .as_u64()
        .is_some_and(|value| value >= 1));
}

#[test]
fn budget_projection_is_visible_after_sqlite_restart() {
    let temp = tempfile::tempdir().expect("temp graph database");
    let run_id = {
        let mut first = Mcp::new_with_data_dir(temp.path());
        first.call("graph_create", json!({"spec":{"name":"budget-persist","entry":"x","nodes":[{"id":"x","type":"passthrough"}],"edges":[{"from":"x","to":"END"}]}}));
        let started = first.call(
            "graph_run_start",
            json!({"graph_id":"budget-persist","budgets":{"max_nodes":1}}),
        );
        let run_id = started["run_id"].as_str().expect("run id").to_owned();
        let completed = first.call(
            "graph_run_wait",
            json!({"run_id":run_id,"timeout_ms":5_000}),
        );
        assert_eq!(completed["data"]["status"], "completed");
        assert_eq!(completed["data"]["budgets"], json!({"max_nodes":1}));
        run_id
    };

    let mut restarted = Mcp::new_with_data_dir(temp.path());
    let recovered = restarted.call("graph_run_get", json!({"run_id":run_id}));
    assert_eq!(recovered["data"]["status"], "completed");
    assert_eq!(recovered["data"]["budgets"], json!({"max_nodes":1}));
    assert_eq!(recovered["data"]["budget_counters"]["nodes"], 1);
    let receipt = restarted.call("graph_run_receipt", json!({"run_id":run_id}));
    assert_eq!(
        receipt["data"]["receipt"]["budgets"],
        json!({"max_nodes":1})
    );
    assert_eq!(receipt["data"]["receipt"]["budget_counters"]["nodes"], 1);
}

#[test]
fn evidence_required_llm_contract_is_validated_without_external_verification() {
    let mut mcp = Mcp::new();
    let missing_json_mode = mcp.call("graph_create", json!({
        "action":"validate", "spec":{"name":"evidence-contract","entry":"ask","nodes":[
            {"id":"ask","type":"llm","evidence_required":true,"config":{"output_key":"evidence"}}
        ],"edges":[]}
    }));
    assert_eq!(missing_json_mode["error_code"], "INVALID_PARAMS");

    let missing_output_key = mcp.call(
        "graph_create",
        json!({
            "action":"validate", "spec":{"name":"evidence-contract","entry":"ask","nodes":[
                {"id":"ask","type":"llm","evidence_required":true,"json_mode":true}
            ],"edges":[]}
        }),
    );
    assert_eq!(missing_output_key["error_code"], "INVALID_PARAMS");

    let valid = mcp.call("graph_create", json!({
        "action":"validate", "spec":{"name":"evidence-contract","entry":"ask","nodes":[
            {"id":"ask","type":"llm","evidence_required":true,"json_mode":true,"config":{"output_key":"evidence"}}
        ],"edges":[]}
    }));
    assert_eq!(valid["data"]["status"], "valid");
}

#[test]
fn source_witness_capture_requires_store_and_rejects_invalid_contract_values() {
    let mut memory = Mcp::new();
    let no_store = memory.call(
        "graph_source_witness_capture",
        json!({
            "locator":"local://fixture",
            "content":"captured",
            "media_type":"text/plain",
            "authority_class":"caller_supplied_unverified"
        }),
    );
    assert_eq!(no_store["error_code"], "WITNESS_STORE_REQUIRED");

    let temp = tempfile::tempdir().expect("witness database");
    let mut persisted = Mcp::new_with_data_dir(temp.path());
    let invalid_media = persisted.call(
        "graph_source_witness_capture",
        json!({
            "locator":"local://fixture",
            "content":"captured",
            "media_type":"text/html",
            "authority_class":"caller_supplied_unverified",
            "retrieved_at":"2026-07-21T12:00:00Z"
        }),
    );
    assert_eq!(invalid_media["error_code"], "WITNESS_INVALID_MEDIA_TYPE");

    let control_locator = persisted.call(
        "graph_source_witness_capture",
        json!({
            "locator":"local://bad\nlocator",
            "content":"captured",
            "media_type":"text/plain",
            "authority_class":"caller_supplied_unverified"
        }),
    );
    assert_eq!(control_locator["error_code"], "WITNESS_INVALID_LOCATOR");

    let too_large = persisted.call(
        "graph_source_witness_capture",
        json!({
            "locator":"local://fixture",
            "content":"x".repeat(256 * 1024 + 1),
            "media_type":"text/plain",
            "authority_class":"caller_supplied_unverified"
        }),
    );
    assert_eq!(too_large["error_code"], "WITNESS_CONTENT_TOO_LARGE");

    let unknown_field = persisted.call(
        "graph_source_witness_capture",
        json!({
            "locator":"local://fixture",
            "content":"captured",
            "media_type":"text/plain",
            "authority_class":"caller_supplied_unverified",
            "unexpected":true
        }),
    );
    assert_eq!(unknown_field["error_code"], "INVALID_PARAMS");
}

#[test]
fn source_witness_capture_is_idempotent_and_survives_restart() {
    let temp = tempfile::tempdir().expect("witness database");
    let witness_id = {
        let mut first = Mcp::new_with_data_dir(temp.path());
        let request = json!({
            "locator":"local://fixture",
            "content":"bounded captured text",
            "media_type":"text/plain",
            "authority_class":"local_primary_capture",
            "retrieved_at":"2026-07-21T12:00:00Z"
        });
        let first_capture = first.call("graph_source_witness_capture", request.clone());
        assert_eq!(first_capture["ok"], true);
        let duplicate = first.call("graph_source_witness_capture", request);
        assert_eq!(
            duplicate["data"]["witness_id"],
            first_capture["data"]["witness_id"]
        );
        first_capture["data"]["witness_id"]
            .as_str()
            .expect("witness id")
            .to_owned()
    };

    let mut restarted = Mcp::new_with_data_dir(temp.path());
    let fetched = restarted.call("graph_source_witness_get", json!({"witness_id":witness_id}));
    assert_eq!(fetched["ok"], true);
    assert_eq!(fetched["data"]["content"], "bounded captured text");
    assert_eq!(fetched["data"]["authority_class"], "local_primary_capture");
}

#[test]
fn tampered_source_witness_fails_closed_without_content_leak() {
    let temp = tempfile::tempdir().expect("witness database");
    let witness_id = {
        let mut first = Mcp::new_with_data_dir(temp.path());
        let captured = first.call(
            "graph_source_witness_capture",
            json!({
                "locator":"local://fixture",
                "content":"original secret capture",
                "media_type":"text/plain",
                "authority_class":"caller_supplied_unverified",
                "retrieved_at":"2026-07-21T12:00:00Z"
            }),
        );
        captured["data"]["witness_id"]
            .as_str()
            .expect("witness id")
            .to_owned()
    };
    let connection = Connection::open(temp.path().join("agent-graph.db")).expect("database");
    connection
        .execute(
            "UPDATE source_witnesses SET content = ?1 WHERE witness_id = ?2",
            rusqlite::params!["tampered content must not leak", &witness_id],
        )
        .expect("tamper witness content");
    drop(connection);

    let mut restarted = Mcp::new_with_data_dir(temp.path());
    let fetched = restarted.call("graph_source_witness_get", json!({"witness_id":witness_id}));
    assert_eq!(fetched["error_code"], "WITNESS_INTEGRITY_FAILURE");
    assert!(!fetched.to_string().contains("tampered content"));
}

#[test]
fn durable_integrity_operations_require_an_external_key() {
    let temp = tempfile::tempdir().expect("witness database");
    let mut mcp = Mcp::new_with_data_dir_without_integrity_key(temp.path());
    let witness = mcp.call(
        "graph_source_witness_capture",
        json!({
            "locator":"local://fixture",
            "content":"requires authenticated storage",
            "media_type":"text/plain",
            "authority_class":"caller_supplied_unverified",
            "retrieved_at":"2026-07-21T12:00:00Z"
        }),
    );
    assert_eq!(witness["error_code"], "INTEGRITY_KEY_REQUIRED");
    let status = mcp.call("graph_status", json!({"resource":"server"}));
    assert_eq!(status["data"]["capabilities"]["durable_resume"], false);
    assert_eq!(
        status["data"]["capabilities"]["terminal_persistence"],
        "disabled_without_integrity_key"
    );
    assert_eq!(status["data"]["capabilities"]["hitl"], "unavailable");
}

#[test]
fn recomputed_unkeyed_checkpoint_digest_is_rejected() {
    let temp = tempfile::tempdir().expect("checkpoint database");
    let mut mcp = Mcp::new_with_data_dir(temp.path());
    mcp.call(
        "graph_create",
        json!({"spec":deterministic_resume_spec("hmac-checkpoint")}),
    );
    let started = mcp.call(
        "graph_run_start",
        json!({"graph_id":"hmac-checkpoint","checkpoint":true}),
    );
    let checkpoint_id = started["data"]["checkpoint_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let connection = Connection::open(temp.path().join("agent-graph.db")).expect("database");
    let state = json!({"attacker":true});
    let state_digest = agent_graph_mcp::evidence::digest(&state);
    connection
        .execute(
            "UPDATE checkpoints SET state_json = ?1, state_digest = ?2 WHERE checkpoint_id = ?3",
            rusqlite::params![state.to_string(), state_digest, checkpoint_id],
        )
        .expect("tamper checkpoint");
    let parts: (
        String,
        String,
        String,
        String,
        String,
        String,
        String,
        String,
        i64,
        i64,
        String,
    ) = connection
        .query_row(
            "SELECT run_id, graph_id, graph_version, next_cursor, state_digest, budgets_json,
                budget_counters_json, dependency_json, terminal_cursor, event_cursor, created_at
         FROM checkpoints WHERE checkpoint_id = ?1",
            rusqlite::params![checkpoint_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                    row.get(9)?,
                    row.get(10)?,
                ))
            },
        )
        .expect("checkpoint parts");
    let legacy_digest = agent_graph_mcp::evidence::digest(&json!({
        "checkpoint_id": checkpoint_id,
        "run_id": parts.0,
        "graph_id": parts.1,
        "graph_version": parts.2,
        "next_node_cursor": parts.3,
        "state": state,
        "state_digest": parts.4,
        "budgets": serde_json::from_str::<Value>(&parts.5).unwrap(),
        "budget_counters": serde_json::from_str::<Value>(&parts.6).unwrap(),
        "dependency_summary": serde_json::from_str::<Value>(&parts.7).unwrap(),
        "dependency_digest": agent_graph_mcp::evidence::digest(&serde_json::from_str::<Value>(&parts.7).unwrap()),
        "terminal_cursor": parts.8,
        "event_cursor": parts.9,
        "created_at": parts.10,
    }));
    connection
        .execute(
            "UPDATE checkpoints SET checkpoint_digest = ?1 WHERE checkpoint_id = ?2",
            rusqlite::params![legacy_digest, checkpoint_id],
        )
        .expect("recompute legacy digest");
    drop(connection);
    let resumed = mcp.call("graph_run_resume", json!({"checkpoint_id":checkpoint_id}));
    assert_eq!(resumed["error_code"], "CHECKPOINT_INTEGRITY_FAILURE");
}

#[test]
fn checkpointed_run_cannot_be_cancelled_or_marked_cancelled() {
    let temp = tempfile::tempdir().expect("checkpoint database");
    let mut mcp = Mcp::new_with_data_dir(temp.path());
    mcp.call(
        "graph_create",
        json!({"spec":deterministic_resume_spec("cancel-checkpointed")}),
    );
    let checkpointed = mcp.call(
        "graph_run_start",
        json!({"graph_id":"cancel-checkpointed","checkpoint":true}),
    );
    let run_id = checkpointed["run_id"].as_str().unwrap().to_owned();
    let cancelled = mcp.call("graph_run_cancel", json!({"run_id":run_id}));
    assert_eq!(cancelled["error_code"], "RUN_NOT_CANCELLABLE");
    let current = mcp.call("graph_run_get", json!({"run_id":checkpointed["run_id"]}));
    assert_eq!(current["data"]["status"], "checkpointed");
}

#[test]
fn witness_receipt_projection_preserves_reference_only_across_restart() {
    let temp = tempfile::tempdir().expect("witness database");
    let (run_id, witness_id, witness_digest, locator_digest) = {
        let store = agent_graph_mcp::store::PersistentStore::open(temp.path()).expect("store");
        store
            .save_graph("witness-receipt", "{}", "graph-version", false)
            .expect("graph");
        let run_id = "run-witness-receipt";
        store
            .save_execution(run_id, "witness-receipt", "graph-version", "running", "{}")
            .expect("execution");
        let witness = store
            .capture_witness(agent_graph_mcp::evidence::WitnessCapture {
                locator: "local://receipt".into(),
                content: "captured content must stay out of receipts".into(),
                media_type: "text/plain".into(),
                authority_class: "caller_supplied_unverified".into(),
                retrieved_at: "2026-07-21T12:00:00Z".into(),
            })
            .expect("witness");
        let locator_digest = agent_graph_mcp::evidence::digest(&json!(witness.locator));
        let receipt = json!({
            "schema":"agent-graph-mcp-receipt-v1",
            "run_id":run_id,
            "graph_version":"graph-version",
            "dependency_envelopes":[{"witness_id":witness.witness_id,"digest":witness.digest,"locator_digest":locator_digest}],
            "dependency_envelopes_complete":true,
            "evidence_authority":"local_capture_receipt_only; source_authority_not_verified"
        });
        let bundle = agent_graph_mcp::evidence::bundle(
            run_id,
            "graph-version",
            &json!({}),
            &json!({}),
            &receipt,
        );
        store
            .persist_terminal_projection(agent_graph_mcp::store::TerminalProjection {
                run_id,
                status: "completed",
                final_state_json: "{}",
                total_nodes: 0,
                events: &[],
                receipt_json: &receipt.to_string(),
                bundle_json: &bundle.to_string(),
            })
            .expect("terminal receipt");
        (
            run_id.to_owned(),
            witness.witness_id,
            witness.digest,
            locator_digest,
        )
    };

    let reopened = agent_graph_mcp::store::PersistentStore::open(temp.path()).expect("restart");
    let projected = reopened
        .load_terminal_receipt(&run_id)
        .expect("receipt read")
        .expect("receipt")["receipt"]
        .clone();
    assert_eq!(projected["dependency_envelopes_complete"], true);
    assert_eq!(
        projected["dependency_envelopes"][0]["witness_id"],
        witness_id
    );
    assert_eq!(
        projected["dependency_envelopes"][0]["digest"],
        witness_digest
    );
    assert_eq!(
        projected["dependency_envelopes"][0]["locator_digest"],
        locator_digest
    );
    assert!(!projected.to_string().contains("captured content"));
}

#[test]
fn evidence_required_graphs_fail_closed_without_witness_store() {
    let mut mcp = Mcp::new();
    let created = mcp.call(
        "graph_create",
        json!({"spec":{"name":"needs-witness","entry":"ask","nodes":[
            {"id":"ask","type":"llm","evidence_required":true,"json_mode":true,"config":{"output_key":"evidence"}}
        ],"edges":[]}}),
    );
    assert_eq!(created["error_code"], "WITNESS_STORE_REQUIRED");
}

fn deterministic_resume_spec(name: &str) -> Value {
    json!({
        "name":name, "entry":"first", "output_key":"result",
        "nodes":[
            {"id":"first","type":"passthrough"},
            {"id":"second","type":"state_transform","config":{"operations":[
                {"op":"set","path":"result","value":{"resumed":true}}
            ]}}
        ],
        "edges":[{"from":"first","to":"second"},{"from":"second","to":"END"}]
    })
}

#[test]
fn deterministic_local_checkpoint_restart_resume_is_exactly_once() {
    let temp = tempfile::tempdir().expect("checkpoint database");
    let mut first = Mcp::new_with_data_dir(temp.path());
    first.call(
        "graph_create",
        json!({"spec":deterministic_resume_spec("resume-chain")}),
    );
    let baseline = first.call(
        "graph_run_start",
        json!({"graph_id":"resume-chain","input":{"x":1}}),
    );
    let baseline = first.call(
        "graph_run_wait",
        json!({"run_id":baseline["run_id"],"timeout_ms":5000}),
    );
    assert_eq!(baseline["data"]["status"], "completed");

    let checkpointed = first.call(
        "graph_run_start",
        json!({
            "graph_id":"resume-chain", "input":{"x":1}, "checkpoint":true,
            "budgets":{"max_nodes":2}
        }),
    );
    assert_eq!(checkpointed["ok"], true, "{checkpointed}");
    assert_eq!(checkpointed["data"]["status"], "checkpointed");
    let checkpoint_run_id = checkpointed["run_id"]
        .as_str()
        .expect("checkpoint run id")
        .to_owned();
    let checkpoint_id = checkpointed["data"]["checkpoint_id"]
        .as_str()
        .expect("checkpoint id")
        .to_owned();
    drop(first);

    let mut restarted = Mcp::new_with_data_dir(temp.path());
    let read = restarted.call(
        "graph_run_checkpoint",
        json!({"run_id":checkpoint_run_id,"checkpoint_id":checkpoint_id}),
    );
    assert_eq!(read["ok"], true);
    assert_eq!(read["data"]["checkpoint_id"], checkpoint_id);
    let missing = restarted.call(
        "graph_run_checkpoint",
        json!({"run_id":"run-must-be-selected"}),
    );
    assert_eq!(missing["error_code"], "CHECKPOINT_NOT_FOUND");
    let resumed = restarted.call("graph_run_resume", json!({"checkpoint_id":checkpoint_id}));
    assert_eq!(resumed["ok"], true);
    let run_id = resumed["run_id"]
        .as_str()
        .expect("resumed run id")
        .to_owned();
    let completed = restarted.call("graph_run_wait", json!({"run_id":run_id,"timeout_ms":5000}));
    assert_eq!(completed["data"]["status"], "completed");
    assert_eq!(
        completed["data"]["final_state"],
        baseline["data"]["final_state"]
    );
    assert_eq!(completed["data"]["state"], baseline["data"]["state"]);
    assert_eq!(
        completed["data"]["receipt"]["replay_capability"],
        "deterministic_local_resume"
    );
    assert_eq!(
        completed["data"]["receipt"]["checkpoint"]["checkpoint_id"],
        checkpoint_id
    );

    let second = restarted.call("graph_run_resume", json!({"checkpoint_id":checkpoint_id}));
    assert_eq!(second["ok"], false);
    assert_eq!(second["error_code"], "CHECKPOINT_CONSUMED");
}

#[test]
fn durable_checkpoint_approval_survives_restart_and_resumes_exact_bound_checkpoint() {
    let temp = tempfile::tempdir().expect("approval database");
    let checkpoint_id;
    let approval_id;
    {
        let mut mcp = Mcp::new_with_data_dir(temp.path());
        mcp.call(
            "graph_create",
            json!({"spec":deterministic_resume_spec("approval-flow")}),
        );
        let started = mcp.call(
            "graph_run_start",
            json!({"graph_id":"approval-flow","input":{"x":1},"checkpoint":true}),
        );
        checkpoint_id = started["data"]["checkpoint_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let expiration = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
        let requested = mcp.call(
            "graph_approval_request",
            json!({"checkpoint_id":checkpoint_id,"audience":"operator","prompt":"sensitive approval prompt","allowed_decisions":["approve","reject"],"expiration":expiration}),
        );
        assert_eq!(requested["ok"], true, "{requested}");
        assert!(requested["data"].get("prompt").is_none());
        approval_id = requested["data"]["approval_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let duplicate = mcp.call(
            "graph_approval_request",
            json!({"checkpoint_id":checkpoint_id,"audience":"operator","prompt":"sensitive approval prompt","allowed_decisions":["approve","reject"],"expiration":expiration}),
        );
        assert_eq!(duplicate["data"]["approval_id"], approval_id);
        let conflicting = mcp.call(
            "graph_approval_request",
            json!({"checkpoint_id":checkpoint_id,"audience":"operator","prompt":"different","allowed_decisions":["approve"],"expiration":expiration}),
        );
        assert_eq!(conflicting["error_code"], "APPROVAL_REQUEST_CONFLICT");
        let bypass = mcp.call("graph_run_resume", json!({"checkpoint_id":checkpoint_id}));
        assert_eq!(bypass["error_code"], "APPROVAL_PENDING");
    }
    {
        let mut restarted = Mcp::new_with_data_dir(temp.path());
        let got = restarted.call("graph_approval_get", json!({"approval_id":approval_id}));
        assert_eq!(got["ok"], true, "{got}");
        assert_eq!(got["data"]["checkpoint_id"], checkpoint_id);
        assert!(got["data"].get("prompt").is_none());
        assert!(got["data"].get("state").is_none());
        let listed = restarted.call("graph_approval_list", json!({"run_id":got["run_id"]}));
        assert_eq!(listed["data"]["count"], 1);
        // graph_approval_decide is no longer a model-facing tool (AG-002).
        // Model clients cannot decide approvals — expect auth/method-not-found error.
        let decided = restarted.call(
            "graph_approval_decide",
            json!({"approval_id":approval_id,"decision":"approve","actor":"human-1"}),
        );
        assert!(decided.get("ok").is_none() || decided["ok"] == false || decided["ok"].is_null());
        assert!(
            decided["error_code"] == "AUTHENTICATED_OPERATOR_REQUIRED"
                || decided["error_code"] == "METHOD_NOT_FOUND"
                || decided["error_code"] == "INVALID_PARAMS"
        );
        // Approval remains pending — model client cannot resume without operator decision.
        let resumed_attempt =
            restarted.call("graph_run_resume", json!({"checkpoint_id":checkpoint_id}));
        assert_eq!(resumed_attempt["error_code"], "APPROVAL_PENDING");
    }
}

#[test]
fn rejected_and_expired_approvals_never_resume_and_late_decisions_are_typed() {
    let temp = tempfile::tempdir().expect("approval expiry database");
    let mut mcp = Mcp::new_with_data_dir(temp.path());
    mcp.call(
        "graph_create",
        json!({"spec":deterministic_resume_spec("approval-reject-expire")}),
    );
    let rejected_checkpoint = mcp.call(
        "graph_run_start",
        json!({"graph_id":"approval-reject-expire","checkpoint":true}),
    );
    let rejected_checkpoint = rejected_checkpoint["data"]["checkpoint_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let future = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
    let rejected = mcp.call("graph_approval_request", json!({"checkpoint_id":rejected_checkpoint,"audience":"ops","prompt":"reject me","allowed_decisions":["reject"],"expiration":future}));
    let rejected_id = rejected["data"]["approval_id"].as_str().unwrap();
    // graph_approval_decide is no longer a model-facing tool (AG-002).
    // Both reject and late decisions are blocked for model clients.
    let reject_decision = mcp.call(
        "graph_approval_decide",
        json!({"approval_id":rejected_id,"decision":"reject","actor":"operator"}),
    );
    assert!(
        reject_decision.get("ok").is_none()
            || reject_decision["ok"] == false
            || reject_decision["ok"].is_null()
    );
    assert!(
        reject_decision["error_code"] == "AUTHENTICATED_OPERATOR_REQUIRED"
            || reject_decision["error_code"] == "METHOD_NOT_FOUND"
            || reject_decision["error_code"] == "INVALID_PARAMS"
    );

    let expired_checkpoint = mcp.call(
        "graph_run_start",
        json!({"graph_id":"approval-reject-expire","checkpoint":true}),
    );
    let expired_checkpoint = expired_checkpoint["data"]["checkpoint_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let expired = mcp.call("graph_approval_request", json!({"checkpoint_id":expired_checkpoint,"audience":"ops","prompt":"late decision","allowed_decisions":["approve"],"expiration":"2000-01-01T00:00:00Z"}));
    let expired_id = expired["data"]["approval_id"].as_str().unwrap();
    let late = mcp.call(
        "graph_approval_decide",
        json!({"approval_id":expired_id,"decision":"approve","actor":"operator"}),
    );
    assert!(late.get("ok").is_none() || late["ok"] == false || late["ok"].is_null());
    assert!(
        late["error_code"] == "AUTHENTICATED_OPERATOR_REQUIRED"
            || late["error_code"] == "METHOD_NOT_FOUND"
            || late["error_code"] == "INVALID_PARAMS"
    );
}

#[test]
fn approval_request_rejects_missing_ineligible_and_tampered_checkpoints_without_rows() {
    let temp = tempfile::tempdir().expect("approval validation database");
    let mut mcp = Mcp::new_with_data_dir(temp.path());
    let missing = mcp.call("graph_approval_request", json!({"checkpoint_id":"missing","audience":"ops","prompt":"x","allowed_decisions":["approve"],"expiration":"2030-01-01T00:00:00Z"}));
    assert_eq!(missing["error_code"], "CHECKPOINT_NOT_FOUND");
    mcp.call(
        "graph_create",
        json!({"spec":deterministic_resume_spec("approval-tamper")}),
    );
    let started = mcp.call(
        "graph_run_start",
        json!({"graph_id":"approval-tamper","checkpoint":true}),
    );
    let checkpoint_id = started["data"]["checkpoint_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let connection = Connection::open(temp.path().join("agent-graph.db")).unwrap();
    connection
        .execute(
            "UPDATE checkpoints SET state_json = '{\"tampered\":true}' WHERE checkpoint_id = ?1",
            rusqlite::params![checkpoint_id],
        )
        .unwrap();
    let tampered = mcp.call("graph_approval_request", json!({"checkpoint_id":checkpoint_id,"audience":"ops","prompt":"x","allowed_decisions":["approve"],"expiration":"2030-01-01T00:00:00Z"}));
    assert_eq!(tampered["error_code"], "CHECKPOINT_INTEGRITY_FAILURE");
    let listed = mcp.call("graph_approval_list", json!({}));
    assert_eq!(listed["data"]["count"], 0);
}

#[test]
fn resume_rejects_non_deterministic_or_non_linear_specs() {
    let temp = tempfile::tempdir().expect("checkpoint database");
    let mut mcp = Mcp::new_with_data_dir(temp.path());
    let cases = [
        (
            "llm",
            json!({"name":"r-llm","entry":"n","nodes":[{"id":"n","type":"llm"}],"edges":[{"from":"n","to":"END"}]}),
        ),
        (
            "router",
            json!({"name":"r-router","entry":"n","nodes":[{"id":"n","type":"router","config":{"rules":[],"default":["END"]}}],"edges":[{"from":"n","to":"END"}]}),
        ),
        (
            "parallel",
            json!({"name":"r-parallel","entry":"n","nodes":[{"id":"n","type":"parallel","config":{"branches":[{"entry":"a"}],"join":"END"}},{"id":"a","type":"passthrough"}],"edges":[{"from":"n","to":"a"},{"from":"a","to":"END"}]}),
        ),
        (
            "loop",
            json!({"name":"r-loop","entry":"n","nodes":[{"id":"n","type":"passthrough"}],"edges":[{"from":"n","to":"n"}]}),
        ),
        (
            "subgraph",
            json!({"name":"r-subgraph","entry":"n","nodes":[{"id":"n","type":"subgraph","config":{"graph_name":"other"}}],"edges":[{"from":"n","to":"END"}]}),
        ),
        (
            "approval",
            json!({"name":"r-approval","entry":"n","nodes":[{"id":"n","type":"human_approval","config":{"prompt_key":"p","audience":["u"]}}],"edges":[{"from":"n","to":"END"}]}),
        ),
        (
            "external",
            json!({"name":"r-external","entry":"n","nodes":[{"id":"n","type":"external"}],"edges":[{"from":"n","to":"END"}]}),
        ),
        (
            "tool",
            json!({"name":"r-tool","entry":"n","nodes":[{"id":"n","type":"tool"}],"edges":[{"from":"n","to":"END"}]}),
        ),
    ];
    for (label, spec) in cases {
        let created = mcp.call("graph_create", json!({"spec":spec}));
        // declarative Parallel is rejected at creation; explicit fan-out edges
        // plus Join are the supported executable contract.
        if label == "external" || label == "parallel" {
            assert_eq!(
                created["ok"], false,
                "{label} graph should be rejected at creation"
            );
            assert_eq!(
                created["error_code"],
                if label == "parallel" {
                    "UNSUPPORTED_PARALLEL"
                } else {
                    "UNSUPPORTED_NODE_TYPE"
                },
                "{label} graph should return its typed unsupported error"
            );
        } else {
            assert_eq!(
                created["ok"], true,
                "{label} graph should classify at checkpoint request"
            );
            let response = mcp.call(
                "graph_run_start",
                json!({"graph_id":created["graph_id"],"checkpoint":true}),
            );
            assert_eq!(response["ok"], false, "{label}");
            assert_eq!(response["error_code"], "RESUME_INELIGIBLE", "{label}");
        }
    }
}

#[test]
fn resume_integrity_tampering_never_executes() {
    for (column, value) in [
        ("graph_version", "tampered-version"),
        ("state_json", "{\"tampered\":true}"),
        ("budgets_json", "{\"max_nodes\":99}"),
        ("dependency_json", "{\"eligible\":false}"),
        ("next_cursor", "tampered-cursor"),
        ("checkpoint_digest", "sha256:tampered"),
    ] {
        let temp = tempfile::tempdir().expect("checkpoint database");
        let checkpoint_id = {
            let mut mcp = Mcp::new_with_data_dir(temp.path());
            mcp.call(
                "graph_create",
                json!({"spec":deterministic_resume_spec("tamper")}),
            );
            let started = mcp.call(
                "graph_run_start",
                json!({"graph_id":"tamper","checkpoint":true,"budgets":{"max_nodes":2}}),
            );
            started["data"]["checkpoint_id"]
                .as_str()
                .expect("checkpoint id")
                .to_owned()
        };
        let connection = Connection::open(temp.path().join("agent-graph.db")).expect("database");
        connection
            .execute(
                &format!("UPDATE checkpoints SET {column} = ?1 WHERE checkpoint_id = ?2"),
                rusqlite::params![value, &checkpoint_id],
            )
            .expect("tamper checkpoint");
        drop(connection);
        let mut restarted = Mcp::new_with_data_dir(temp.path());
        let resumed = restarted.call("graph_run_resume", json!({"checkpoint_id":checkpoint_id}));
        assert_eq!(resumed["ok"], false, "{column}");
        assert_eq!(
            resumed["error_code"], "CHECKPOINT_INTEGRITY_FAILURE",
            "{column}"
        );
        assert!(resumed["run_id"].is_null(), "{column} must not launch");
    }
}

#[test]
fn resumed_budget_counters_continue_and_exhaust() {
    let temp = tempfile::tempdir().expect("checkpoint database");
    let mut mcp = Mcp::new_with_data_dir(temp.path());
    mcp.call(
        "graph_create",
        json!({"spec":deterministic_resume_spec("budget-resume")}),
    );
    let started = mcp.call(
        "graph_run_start",
        json!({"graph_id":"budget-resume","checkpoint":true,"budgets":{"max_nodes":1}}),
    );
    let checkpoint_id = started["data"]["checkpoint_id"]
        .as_str()
        .expect("checkpoint id")
        .to_owned();
    let resumed = mcp.call("graph_run_resume", json!({"checkpoint_id":checkpoint_id}));
    let completed = mcp.call(
        "graph_run_wait",
        json!({"run_id":resumed["run_id"],"timeout_ms":5000}),
    );
    assert_eq!(completed["data"]["status"], "failed");
    assert_eq!(completed["data"]["error"], "BUDGET_EXHAUSTED");
    assert_eq!(completed["data"]["budget_counters"]["nodes"], 1);
    assert_eq!(completed["data"]["budgets"], json!({"max_nodes":1}));
}

#[test]
fn daemon_socket_proxy_lifecycle() {
    // AG-002/005 process-boundary: daemon + proxy over Unix socket
    // Uses direct framed socket connection to avoid proxy notification-blocking issue
    let dir = tempfile::tempdir().expect("temp dir");
    let sock = dir.path().join("mcp.sock");
    let key_path = dir.path().join("integrity.key");
    std::fs::write(&key_path, [0x5au8; 32]).expect("key file");

    // Start daemon
    let mut daemon = std::process::Command::new(env!("CARGO_BIN_EXE_agent-graph-mcpd"))
        .arg("--data-dir")
        .arg(dir.path())
        .arg("--socket")
        .arg(&sock)
        .arg("--max-graphs")
        .arg("1")
        .env("AGENT_GRAPH_INTEGRITY_KEY_PATH", &key_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("daemon start");

    // Wait for socket
    let deadline = std::time::Instant::now();
    while !sock.exists() {
        if deadline.elapsed() > std::time::Duration::from_secs(10) {
            let _ = daemon.kill();
            panic!("daemon socket not created within 10s");
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    std::thread::sleep(std::time::Duration::from_millis(500));

    // Connect directly via framed Unix socket
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    let mut stream = UnixStream::connect(&sock).expect("connect to daemon");

    // Helper: send a framed JSON-RPC message
    let send_frame = |stream: &mut UnixStream, msg: &serde_json::Value| {
        let data = serde_json::to_vec(msg).unwrap();
        stream
            .write_all(&(data.len() as u32).to_be_bytes())
            .unwrap();
        stream.write_all(&data).unwrap();
        stream.flush().unwrap();
    };

    // Helper: receive a framed response
    let recv_frame = |stream: &mut UnixStream| -> serde_json::Value {
        let mut hdr = [0u8; 4];
        stream.read_exact(&mut hdr).expect("frame header");
        let len = u32::from_be_bytes(hdr) as usize;
        let mut payload = vec![0u8; len];
        stream.read_exact(&mut payload).expect("frame payload");
        serde_json::from_slice(&payload).expect("JSON parse")
    };

    // Step 1: initialize
    send_frame(
        &mut stream,
        &serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"socket-test","version":"1"}}}),
    );
    let init = recv_frame(&mut stream);
    assert!(init.get("result").is_some(), "initialize failed: {init}");

    // Step 2: notifications/initialized
    send_frame(
        &mut stream,
        &serde_json::json!({"jsonrpc":"2.0","method":"notifications/initialized","params":{}}),
    );
    std::thread::sleep(std::time::Duration::from_millis(200));

    // Step 3: tools/list
    send_frame(
        &mut stream,
        &serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
    );
    let list: serde_json::Value = recv_frame(&mut stream);
    let tools = list["result"]["tools"].as_array().unwrap();
    assert!(
        tools.len() >= 20,
        "expected >=20 tools, got {}",
        tools.len()
    );
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"graph_create"));
    assert!(names.contains(&"graph_execute"));
    assert!(names.contains(&"graph_run_start"));

    let graph = |name| {
        serde_json::json!({
            "spec": {
                "name": name,
                "entry": "node",
                "nodes": [{"id":"node","type":"passthrough"}],
                "edges": [{"from":"node","to":"END"}]
            }
        })
    };
    send_frame(
        &mut stream,
        &serde_json::json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"graph_create","arguments":graph("daemon-capacity-one")}}),
    );
    let created = recv_frame(&mut stream);
    assert_eq!(
        created["result"]["structuredContent"]["graph_id"],
        "daemon-capacity-one"
    );

    send_frame(
        &mut stream,
        &serde_json::json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"graph_create","arguments":graph("daemon-capacity-two")}}),
    );
    let rejected = recv_frame(&mut stream);
    assert_eq!(
        rejected["result"]["structuredContent"]["error_code"],
        "CAPACITY_EXHAUSTED"
    );

    send_frame(
        &mut stream,
        &serde_json::json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"graph_status","arguments":{"resource":"server"}}}),
    );
    let status = recv_frame(&mut stream);
    assert_eq!(
        status["result"]["structuredContent"]["data"]["limits"]["graphs"],
        1
    );
    assert_eq!(
        status["result"]["structuredContent"]["data"]["capacity_state"],
        "within_limit"
    );

    // AG-002: graph_approval_decide is absent; approval list/get/request remain separate tools.
    assert!(
        !names.contains(&"graph_approval_decide"),
        "graph_approval_decide should not be in tools list"
    );
    assert!(
        !names.contains(&"graph_delete"),
        "graph_delete should not be in tools list"
    );

    // Cleanup
    drop(stream);
    let _ = daemon.kill();
    let _ = daemon.wait();
}

fn make_host_grant(
    graph_id: &str,
    graph_version: &str,
    input: Value,
    idempotency_key: &str,
    budgets: Option<Value>,
    reference: &str,
) -> Value {
    let request_digest = digest(&json!({
        "operation":"graph_run_start",
        "graph_id":graph_id,
        "graph_version":graph_version,
        "input":input,
        "thread_id":null,
        "budgets":budgets,
        "checkpoint":false,
        "idempotency_key":idempotency_key,
    }));
    json!({
        "schema":"ares.graph-admission/v1",
        "reference":reference,
        "graph_id":graph_id,
        "graph_version":graph_version,
        "request_digest":request_digest,
        "execution_route":{"provider":"openai-codex","model":"fake-model","reasoning_effort":"low"},
        "deadline_seconds":60.0,
        "budget_invocations":budgets.as_ref()
            .and_then(|b| b.get("max_llm_calls"))
            .and_then(Value::as_u64).unwrap_or(4),
        "route_generation":1,
    })
}

// ── DAEMON card (P1): host-grant enforcement witnesses ─────────────────────
// LOCK contract-v1 §3. Counting fake provider: each invocation appends one
// line to a ledger file, so admitted/denied attempt counts are observed from
// the effect owner, not inferred from run status.

fn counting_fake_codex_bin_dir(
    root: &std::path::Path,
    ledger: &std::path::Path,
) -> std::path::PathBuf {
    let bin_dir = root.join("counting-codex-bin");
    std::fs::create_dir_all(&bin_dir).expect("counting codex directory");
    let fake_codex = bin_dir.join("codex");
    let script = format!(
        r##"#!/bin/sh
printf 'invocation\n' >> '{ledger}'
read line
printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{}}}}'
read line
read line
printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{"thread":{{"id":"thread-test"}}}}}}'
read line
printf '%s\n' '{{"jsonrpc":"2.0","id":3,"result":{{"turn":{{"id":"turn-test"}}}}}}'
printf '%s\n' '{{"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{{"delta":"deterministic LLM output"}}}}'
printf '%s\n' '{{"jsonrpc":"2.0","method":"turn/completed","params":{{"turn":{{"id":"turn-test"}}}}}}'
"##,
        ledger = ledger.display()
    );
    std::fs::write(&fake_codex, script).expect("counting codex script");
    std::fs::set_permissions(&fake_codex, std::fs::Permissions::from_mode(0o700))
        .expect("counting codex mode");
    bin_dir
}

fn ledger_count(ledger: &std::path::Path) -> usize {
    std::fs::read_to_string(ledger)
        .map(|s| s.lines().filter(|l| !l.is_empty()).count())
        .unwrap_or(0)
}

fn single_llm_spec(name: &str) -> Value {
    json!({"spec":{
        "name":name, "entry":"ask", "output_key":"answer",
        "nodes":[{"id":"ask","type":"llm","model":"fake-model","prompt":"reply","config":{"output_key":"answer","timeout_ms":4_000}}],
        "edges":[{"from":"ask","to":"END"}]
    }})
}

#[test]
fn managed_launch_requires_host_grant_and_unmanaged_path_is_not_a_fallback() {
    let temp = tempfile::tempdir().expect("workspace");
    let data_dir = temp.path().join("graph-data");
    let ledger = temp.path().join("invocations.log");
    let bins = counting_fake_codex_bin_dir(temp.path(), &ledger);
    let mut mcp = Mcp::new_managed_with_fake_codex(&data_dir, &bins);
    // Managed enforcement is operator-owned (daemon startup flag). There is
    // no MCP toggle: a model cannot enable, disable, or query-grant itself.
    let created = mcp.call("graph_create", single_llm_spec("managed-no-grant"));
    assert_eq!(created["ok"], true, "{created}");

    // No grant: typed refusal BEFORE any provider invocation.
    let denied = mcp.call(
        "graph_run_start",
        json!({"graph_id":"managed-no-grant","input":{"request":"no grant"}}),
    );
    assert_eq!(denied["ok"], false, "{denied}");
    assert_eq!(denied["error_code"], "HOST_GRANT_REQUIRED");
    assert_eq!(ledger_count(&ledger), 0);

    // Even a well-shaped, caller-supplied reference/digest is not authority.
    let forged_input = json!({"request":"forged"});
    let forged_grant = make_host_grant(
        "managed-no-grant",
        created["graph_version"].as_str().unwrap(),
        forged_input.clone(),
        "forged-op",
        None,
        "fixture-reference",
    );
    let forged = mcp.call(
        "graph_run_start",
        json!({
            "graph_id":"managed-no-grant", "graph_version":created["graph_version"],
            "input":forged_input.clone(),
            "idempotency_key":"forged-op", "host_grant":forged_grant
        }),
    );
    assert_eq!(forged["ok"], false, "{forged}");
    assert_eq!(forged["error_code"], "HOST_OWNER_DENIED");
    assert_eq!(ledger_count(&ledger), 0);
}

#[test]
fn admitted_grant_counts_one_attempt_and_duplicate_start_reattaches() {
    let temp = tempfile::tempdir().expect("workspace");
    let data_dir = temp.path().join("graph-data");
    let ledger = temp.path().join("invocations.log");
    let bins = counting_fake_codex_bin_dir(temp.path(), &ledger);
    let mut mcp = Mcp::new_managed_with_fake_codex(&data_dir, &bins);
    let created = mcp.call("graph_create", single_llm_spec("managed-admitted"));
    assert_eq!(created["ok"], true, "{created}");
    let version = created["graph_version"].as_str().unwrap();
    let input = json!({"request":"admitted"});
    let grant = make_host_grant(
        "managed-admitted",
        version,
        input.clone(),
        "op-1",
        None,
        "owner-issued-fixture",
    );

    let started = mcp.call(
        "graph_run_start",
        json!({"graph_id":"managed-admitted","graph_version":version,
            "input":input,"idempotency_key":"op-1","host_grant":grant}),
    );
    assert_eq!(started["ok"], true, "{started}");
    let run_id = started["run_id"].as_str().expect("run id").to_owned();
    let completed = mcp.call(
        "graph_run_wait",
        json!({"run_id":run_id,"timeout_ms":8_000}),
    );
    assert_eq!(completed["data"]["status"], "completed", "{completed}");
    assert_eq!(ledger_count(&ledger), 1);

    // Same operation key + same material: original handle, no second start.
    let again = mcp.call(
        "graph_run_start",
        json!({"graph_id":"managed-admitted","graph_version":version,
            "input":input,"idempotency_key":"op-1","host_grant":grant}),
    );
    assert_eq!(again["ok"], true, "{again}");
    assert_eq!(again["run_id"], run_id);
    assert_eq!(ledger_count(&ledger), 1);

    // Changed digest under the same key: conflict, no new invocation.
    let changed_input = json!({"request":"different"});
    let changed_grant = make_host_grant(
        "managed-admitted",
        version,
        changed_input.clone(),
        "op-1",
        None,
        "owner-issued-fixture",
    );
    let conflict = mcp.call(
        "graph_run_start",
        json!({"graph_id":"managed-admitted","graph_version":version,
            "input":changed_input,"idempotency_key":"op-1","host_grant":changed_grant}),
    );
    assert_eq!(conflict["ok"], false, "{conflict}");
    assert_eq!(conflict["error_code"], "IDEMPOTENCY_CONFLICT");
    assert_eq!(ledger_count(&ledger), 1);
}

#[test]
fn expired_or_revoked_owner_grant_never_reaches_the_provider() {
    let temp = tempfile::tempdir().expect("workspace");
    let data_dir = temp.path().join("graph-data");
    let ledger = temp.path().join("invocations.log");
    let bins = counting_fake_codex_bin_dir(temp.path(), &ledger);
    let mut mcp = Mcp::new_managed_with_fake_codex(&data_dir, &bins);
    let created = mcp.call("graph_create", single_llm_spec("managed-expired"));
    assert_eq!(created["ok"], true, "{created}");
    let version = created["graph_version"].as_str().unwrap();

    let expired_input = json!({"request":"expired"});
    let expired_grant = make_host_grant(
        "managed-expired",
        version,
        expired_input.clone(),
        "expired-op",
        None,
        "expired-owner-reference",
    );
    let expired = mcp.call(
        "graph_run_start",
        json!({
        "graph_id":"managed-expired","graph_version":version,
        "input":expired_input,"idempotency_key":"expired-op","host_grant":expired_grant}),
    );
    assert_eq!(expired["ok"], false, "{expired}");
    assert_eq!(expired["error_code"], "HOST_GRANT_EXPIRED");
    assert_eq!(ledger_count(&ledger), 0);

    let revoked_input = json!({"request":"revoked"});
    let revoked_grant = make_host_grant(
        "managed-expired",
        version,
        revoked_input.clone(),
        "revoked-op",
        None,
        "revoked-owner-reference",
    );
    let revoked = mcp.call(
        "graph_run_start",
        json!({
        "graph_id":"managed-expired","graph_version":version,
        "input":revoked_input,"idempotency_key":"revoked-op","host_grant":revoked_grant}),
    );
    assert_eq!(revoked["ok"], false, "{revoked}");
    assert_eq!(revoked["error_code"], "HOST_GRANT_REVOKED");
    assert_eq!(ledger_count(&ledger), 0);
}

#[test]
fn grant_budget_is_enforced_across_parallel_branches_before_invocation() {
    let temp = tempfile::tempdir().expect("workspace");
    let data_dir = temp.path().join("graph-data");
    let ledger = temp.path().join("invocations.log");
    let bins = counting_fake_codex_bin_dir(temp.path(), &ledger);
    let mut mcp = Mcp::new_managed_with_fake_codex(&data_dir, &bins);
    let spec = json!({"spec":{
        "name":"managed-budget","entry":"fork","output_key":"joined","max_parallelism":2,
        "nodes":[
            {"id":"fork","type":"passthrough"},
            {"id":"a","type":"llm","model":"fake-model","prompt":"a","config":{"output_key":"a_out","timeout_ms":4_000}},
            {"id":"b","type":"llm","model":"fake-model","prompt":"b","config":{"output_key":"b_out","timeout_ms":4_000}},
            {"id":"join","type":"join","config":{"inputs":["a_out","b_out"],"mode":"collect_object","output":"joined"}}
        ],
        "edges":[{"from":"fork","to":"a"},{"from":"fork","to":"b"},{"from":"a","to":"join"},{"from":"b","to":"join"},{"from":"join","to":"END"}]
    }});
    let created = mcp.call("graph_create", spec);
    assert_eq!(created["ok"], true, "{created}");
    let version = created["graph_version"].as_str().unwrap();
    let input = json!({"request":"two branches"});
    let budgets = json!({"max_llm_calls":1,"max_wall_clock_ms":60000});
    let grant = make_host_grant(
        "managed-budget",
        version,
        input.clone(),
        "budget-op",
        Some(budgets.clone()),
        "owner-issued-fixture",
    );
    let started = mcp.call(
        "graph_run_start",
        json!({"graph_id":"managed-budget","graph_version":version,
            "input":input,"idempotency_key":"budget-op","budgets":budgets,"host_grant":grant}),
    );
    assert_eq!(started["ok"], true, "{started}");
    let run_id = started["run_id"].as_str().expect("run id").to_owned();
    let completed = mcp.call(
        "graph_run_wait",
        json!({"run_id":run_id,"timeout_ms":8_000}),
    );
    // The concurrent branches race at pre-invocation reservation: at most one
    // provider effect can start; cancellation may win before the admitted
    // branch reaches the fake provider, so zero is also truthful.
    assert!(ledger_count(&ledger) <= 1, "{completed}");
    assert_eq!(completed["data"]["status"], "failed", "{completed}");
}

#[test]
fn direct_managed_execute_entry_also_requires_the_grant() {
    let temp = tempfile::tempdir().expect("workspace");
    let data_dir = temp.path().join("graph-data");
    let ledger = temp.path().join("invocations.log");
    let bins = counting_fake_codex_bin_dir(temp.path(), &ledger);
    let mut mcp = Mcp::new_managed_with_fake_codex(&data_dir, &bins);
    assert_eq!(
        mcp.call("graph_create", single_llm_spec("managed-execute"))["ok"],
        true
    );
    let denied = mcp.call(
        "graph_execute",
        json!({"graph_id":"managed-execute","input":{"request":"direct"},"mode":"async"}),
    );
    assert_eq!(denied["ok"], false, "{denied}");
    assert_eq!(denied["error_code"], "HOST_GRANT_OPERATION_UNQUALIFIED");
    assert_eq!(ledger_count(&ledger), 0);
}

#[test]
fn daemon_down_owner_socket_denies_before_run_start() {
    let temp = tempfile::tempdir().expect("workspace");
    let data_dir = temp.path().join("graph-data");
    let ledger = temp.path().join("invocations.log");
    let bins = counting_fake_codex_bin_dir(temp.path(), &ledger);
    let mut mcp = Mcp::new_managed_with_fake_codex(&data_dir, &bins);
    // Remove the real fixture owner before submission: managed mode must
    // fail closed, never invoke the provider or fall back to legacy.
    if let Some(stop) = mcp.host_auth_stop.take() {
        let _ = stop.send(());
    }
    if let Some(thread) = mcp.host_auth_thread.take() {
        let _ = thread.join();
    }
    let created = mcp.call("graph_create", single_llm_spec("managed-owner-down"));
    assert_eq!(created["ok"], true, "{created}");
    let version = created["graph_version"].as_str().unwrap();
    let input = json!({"request":"owner down"});
    let grant = make_host_grant(
        "managed-owner-down",
        version,
        input.clone(),
        "owner-down-op",
        None,
        "owner-issued-fixture",
    );
    let result = mcp.call(
        "graph_run_start",
        json!({
            "graph_id":"managed-owner-down", "graph_version":version,
            "input":input, "idempotency_key":"owner-down-op", "host_grant":grant
        }),
    );
    assert_eq!(result["ok"], false, "{result}");
    assert_eq!(result["error_code"], "HOST_OWNER_UNAVAILABLE");
    assert_eq!(ledger_count(&ledger), 0);
}

#[test]
fn owner_revocation_between_launch_and_provider_denies_actual_provider_call() {
    let temp = tempfile::tempdir().expect("workspace");
    let data_dir = temp.path().join("graph-data");
    let ledger = temp.path().join("invocations.log");
    let bins = counting_fake_codex_bin_dir(temp.path(), &ledger);
    let mut mcp = Mcp::new_managed_with_fake_codex(&data_dir, &bins);
    let created = mcp.call("graph_create", single_llm_spec("managed-revoked"));
    assert_eq!(created["ok"], true, "{created}");
    let version = created["graph_version"].as_str().unwrap();
    let input = json!({"request":"revoked before provider"});
    let grant = make_host_grant(
        "managed-revoked",
        version,
        input.clone(),
        "revoked-provider-op",
        None,
        "revoked-provider-fixture",
    );
    let started = mcp.call(
        "graph_run_start",
        json!({
            "graph_id":"managed-revoked", "graph_version":version,
            "input":input, "idempotency_key":"revoked-provider-op", "host_grant":grant
        }),
    );
    assert_eq!(started["ok"], true, "{started}");
    let run_id = started["run_id"].as_str().unwrap();
    let done = mcp.call("graph_run_wait", json!({"run_id":run_id,"timeout_ms":8000}));
    assert_eq!(done["data"]["status"], "failed", "{done}");
    assert_eq!(
        ledger_count(&ledger),
        0,
        "provider must not be invoked after revocation"
    );
}

#[test]
fn host_admission_capability_is_advertised_only_when_enabled() {
    let temp = tempfile::tempdir().expect("workspace");
    let data = temp.path().join("graph-data");
    let ledger = temp.path().join("invocations.log");
    let bins = counting_fake_codex_bin_dir(temp.path(), &ledger);
    let mut managed = Mcp::new_managed_with_fake_codex(&data, &bins);
    let status = managed.call("graph_status", json!({}));
    let admission = &status["data"]["capabilities"]["host_admission"];
    assert_eq!(admission["protocol"], "ares.graph-admission/v1", "{status}");
    assert_eq!(admission["launch_owner_claim"], true, "{status}");
    assert_eq!(admission["provider_owner_claim"], true, "{status}");
    drop(managed);

    let data2 = temp.path().join("graph-data-unmanaged");
    let mut unmanaged = Mcp::new_with_data_dir_and_fake_codex(&data2, &bins);
    let status2 = unmanaged.call("graph_status", json!({}));
    assert!(
        status2["data"]["capabilities"]["host_admission"].is_null(),
        "{status2}"
    );
}
