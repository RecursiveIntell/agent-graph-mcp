//! Resume a failed or interrupted run from its last completed step.
//!
//! Real daemon, real proxy, real SQLite; only the model provider is faked, so
//! every provider call is observable and failures and hangs are deterministic.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use rusqlite::Connection;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::{fs::PermissionsExt, net::UnixStream};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Prompts carry a `TAG-x` marker naming the node that sent them.
#[derive(Default)]
struct Provider {
    calls: Vec<String>,
    fail: Vec<String>,
    hang: Vec<String>,
}

fn start_provider() -> (String, Arc<Mutex<Provider>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind provider");
    let url = format!("http://{}/v1", listener.local_addr().expect("addr"));
    let state = Arc::new(Mutex::new(Provider::default()));
    let shared = state.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let shared = shared.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let mut length = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let lower = line.to_ascii_lowercase();
                    if let Some(value) = lower.strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap_or(0);
                    }
                    if line == "\r\n" {
                        break;
                    }
                }
                let mut body = vec![0; length];
                if reader.read_exact(&mut body).is_err() {
                    return;
                }
                let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let prompt = request["messages"].to_string();
                let tag = prompt
                    .split("TAG-")
                    .nth(1)
                    .map(|rest| {
                        rest.chars()
                            .take_while(char::is_ascii_alphanumeric)
                            .collect::<String>()
                    })
                    .unwrap_or_default();
                let (fail, hang) = {
                    let mut p = shared.lock().expect("provider");
                    if tag.is_empty() {
                        return; // health probe
                    }
                    p.calls.push(tag.clone());
                    (p.fail.contains(&tag), p.hang.contains(&tag))
                };
                if hang {
                    std::thread::sleep(Duration::from_secs(60));
                    return;
                }
                let (status, payload) = if fail {
                    ("500 Internal Server Error", json!({"error":"boom"}))
                } else {
                    (
                        "200 OK",
                        json!({"id":"x","object":"chat.completion","model":"fake",
                            "choices":[{"index":0,"finish_reason":"stop",
                                "message":{"role":"assistant","content":format!("out-{tag}")}}]}),
                    )
                };
                let payload = payload.to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
            });
        }
    });
    (url, state)
}

struct Daemon {
    root: tempfile::TempDir,
    base_url: String,
    daemon: Child,
    proxy: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    id: u64,
}

impl Daemon {
    fn new(base_url: &str) -> Self {
        let root = tempfile::tempdir().expect("root");
        let key = root.path().join("key");
        std::fs::write(&key, [9u8; 32]).expect("key");
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).expect("chmod");
        let (daemon, proxy, input, output) = Self::spawn(root.path().to_path_buf(), base_url);
        let mut d = Self {
            root,
            base_url: base_url.into(),
            daemon,
            proxy,
            input,
            output,
            id: 0,
        };
        d.initialize();
        d
    }

    fn spawn(root: PathBuf, base_url: &str) -> (Child, Child, ChildStdin, BufReader<ChildStdout>) {
        let socket = root.join("run/mcp.sock");
        let daemon = Command::new(env!("CARGO_BIN_EXE_agent-graph-mcpd"))
            .args(["--data-dir"])
            .arg(root.join("store"))
            .arg("--socket")
            .arg(&socket)
            .args(["--base-url", base_url, "--model", "fake"])
            .env("AGENT_GRAPH_INTEGRITY_KEY_PATH", root.join("key"))
            .env_remove("AGENT_GRAPH_MANAGED_ENFORCEMENT")
            .env_remove("AGENT_GRAPH_API_KEY")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("daemon");
        let deadline = Instant::now() + Duration::from_secs(20);
        while UnixStream::connect(&socket).is_err() {
            assert!(Instant::now() < deadline, "daemon not ready");
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut proxy = Command::new(env!("CARGO_BIN_EXE_agent-graph-mcp"))
            .arg("--socket")
            .arg(&socket)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("proxy");
        let input = proxy.stdin.take().expect("stdin");
        let output = BufReader::new(proxy.stdout.take().expect("stdout"));
        (daemon, proxy, input, output)
    }

    fn initialize(&mut self) {
        self.rpc(
            "initialize",
            json!({"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"t","version":"1"}}),
        );
        writeln!(
            self.input,
            "{}",
            json!({"jsonrpc":"2.0","method":"notifications/initialized"})
        )
        .expect("notify");
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        writeln!(
            self.input,
            "{}",
            json!({"jsonrpc":"2.0","id":self.id,"method":method,"params":params})
        )
        .expect("write");
        self.input.flush().expect("flush");
        loop {
            let mut line = String::new();
            assert!(
                self.output.read_line(&mut line).expect("read") > 0,
                "proxy closed during {method}"
            );
            let value: Value = serde_json::from_str(&line).expect("json");
            if value["id"] == self.id {
                return value;
            }
        }
    }

    fn call(&mut self, name: &str, arguments: Value) -> Value {
        let response = self.rpc("tools/call", json!({"name":name,"arguments":arguments}));
        response["result"]["structuredContent"].clone()
    }

    /// SIGKILL: no shutdown path runs, exactly like a crash or power loss.
    fn crash_and_restart(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        let _ = self.proxy.kill();
        let _ = self.proxy.wait();
        let (daemon, proxy, input, output) =
            Self::spawn(self.root.path().to_path_buf(), &self.base_url);
        self.daemon = daemon;
        self.proxy = proxy;
        self.input = input;
        self.output = output;
        self.initialize();
    }

    fn db(&self) -> Connection {
        Connection::open(self.root.path().join("store/agent-graph.db")).expect("db")
    }

    fn create(&mut self, spec: Value) {
        let created = self.call("graph_create", json!({ "spec": spec }));
        assert_eq!(created["ok"], true, "create: {created}");
    }

    fn start(&mut self, graph: &str, budgets: Value) -> String {
        let mut args = json!({"graph_id":graph,"input":{"request":"go"}});
        if !budgets.is_null() {
            args["budgets"] = budgets;
        }
        let started = self.call("graph_run_start", args);
        assert_eq!(started["ok"], true, "start: {started}");
        started["run_id"].as_str().expect("run id").to_owned()
    }

    fn wait(&mut self, run_id: &str) -> Value {
        self.call(
            "graph_run_wait",
            json!({"run_id":run_id,"timeout_ms":20_000}),
        )["data"]
            .clone()
    }

    fn resume(&mut self, run_id: &str) -> Value {
        self.call("graph_run_resume", json!({ "run_id": run_id }))
    }

    /// Resume, expect acceptance, and return the new run's terminal record.
    fn resume_and_wait(&mut self, run_id: &str) -> Value {
        let resumed = self.resume(run_id);
        assert_eq!(resumed["ok"], true, "resume: {resumed}");
        let new_id = resumed["run_id"].as_str().expect("new run id").to_owned();
        assert_ne!(new_id, run_id, "resume must not overwrite the failed run");
        self.wait(&new_id)
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.proxy.kill();
        let _ = self.proxy.wait();
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

fn llm(id: &str, input: &str) -> Value {
    json!({"id":id,"type":"llm","prompt":format!("TAG-{id} {{{input}}}"),
        "config":{"input_key":input,"output_key":id}})
}

fn chain(name: &str) -> Value {
    json!({"name":name,"entry":"a","output_key":"c",
        "nodes":[llm("a","request"), llm("b","a"), llm("c","b")],
        "edges":[{"from":"a","to":"b"},{"from":"b","to":"c"},{"from":"c","to":"END"}]})
}

fn fan(name: &str) -> Value {
    json!({"name":name,"entry":"a","output_key":"j",
        "nodes":[llm("a","request"), llm("l","a"), llm("r","a"),
            {"id":"j","type":"join","config":{"inputs":["l","r"],"output":"j","mode":"collect_object"}}],
        "edges":[{"from":"a","to":"l"},{"from":"a","to":"r"},{"from":"l","to":"j"},
            {"from":"r","to":"j"},{"from":"j","to":"END"}]})
}

fn wait_for_call(provider: &Arc<Mutex<Provider>>, tag: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !provider
        .lock()
        .unwrap()
        .calls
        .iter()
        .any(|call| call == tag)
    {
        assert!(Instant::now() < deadline, "provider never saw {tag}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn calls(provider: &Arc<Mutex<Provider>>) -> Vec<String> {
    provider.lock().unwrap().calls.clone()
}

fn count(provider: &Arc<Mutex<Provider>>, tag: &str) -> usize {
    calls(provider).iter().filter(|call| *call == tag).count()
}

#[test]
fn failed_run_resumes_after_the_last_completed_step() {
    let (url, provider) = start_provider();
    provider.lock().unwrap().fail = vec!["b".into()];
    let mut d = Daemon::new(&url);
    d.create(chain("chain"));
    let run = d.start("chain", Value::Null);
    let failed = d.wait(&run);
    assert_eq!(failed["status"], "failed", "{failed}");
    assert_eq!(
        d.call("graph_run_get", json!({"run_id":run}))["data"]["resume_available"],
        true
    );

    provider.lock().unwrap().fail.clear();
    let done = d.resume_and_wait(&run);
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(done["final_state"], "out-c");
    assert_eq!(count(&provider, "a"), 1, "{:?}", calls(&provider));
    assert_eq!(count(&provider, "b"), 2);
    assert_eq!(count(&provider, "c"), 1);
    assert_eq!(done["receipt"]["resumed_from"]["run_id"], run.as_str());
    assert_eq!(done["receipt"]["resumed_from"]["completed_steps"], 1);
    assert_eq!(done["receipt"]["resumed_from"]["frontier"], json!(["b"]));

    // The failed attempt stays as it was, and cannot be resumed twice.
    let old = d.call("graph_run_get", json!({"run_id":run}))["data"].clone();
    assert_eq!(old["status"], "failed", "{old}");
    let again = d.resume(&run);
    assert_eq!(again["error_code"], "RUN_ALREADY_RESUMED", "{again}");
    assert_eq!(count(&provider, "b"), 2);
}

#[test]
fn a_resumed_run_that_fails_again_can_be_resumed_again() {
    let (url, provider) = start_provider();
    provider.lock().unwrap().fail = vec!["b".into()];
    let mut d = Daemon::new(&url);
    d.create(chain("twice"));
    let first = d.start("twice", Value::Null);
    d.wait(&first);
    provider.lock().unwrap().fail = vec!["c".into()];
    let resumed = d.resume(&first);
    let second = resumed["run_id"].as_str().expect("second").to_owned();
    assert_eq!(d.wait(&second)["status"], "failed");
    provider.lock().unwrap().fail.clear();
    let done = d.resume_and_wait(&second);
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(done["receipt"]["resumed_from"]["completed_steps"], 2);
    assert_eq!(count(&provider, "a"), 1);
    assert_eq!(count(&provider, "b"), 2);
    assert_eq!(count(&provider, "c"), 2);
}

#[test]
fn run_killed_mid_step_resumes_after_daemon_restart() {
    let (url, provider) = start_provider();
    provider.lock().unwrap().hang = vec!["b".into()];
    let mut d = Daemon::new(&url);
    d.create(chain("killed"));
    let run = d.start("killed", Value::Null);
    wait_for_call(&provider, "b");
    d.crash_and_restart();

    let recovered = d.call("graph_run_get", json!({"run_id":run}))["data"].clone();
    assert_eq!(recovered["status"], "interrupted_non_resumable");
    assert_eq!(recovered["resume_available"], true, "{recovered}");
    let triage = d.call("graph_run_triage", json!({}))["data"].clone();
    assert_eq!(triage["runs"][0]["resume_available"], true, "{triage}");
    assert_eq!(
        count(&provider, "b"),
        1,
        "restart must not resume by itself"
    );

    provider.lock().unwrap().hang.clear();
    let done = d.resume_and_wait(&run);
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(done["final_state"], "out-c");
    assert_eq!(count(&provider, "a"), 1);
    assert_eq!(count(&provider, "b"), 2);
}

#[test]
fn run_killed_in_the_first_step_resumes_from_the_start() {
    let (url, provider) = start_provider();
    provider.lock().unwrap().hang = vec!["a".into()];
    let mut d = Daemon::new(&url);
    d.create(chain("early"));
    let run = d.start("early", Value::Null);
    wait_for_call(&provider, "a");
    d.crash_and_restart();
    provider.lock().unwrap().hang.clear();
    let done = d.resume_and_wait(&run);
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(done["receipt"]["resumed_from"]["completed_steps"], 0);
}

#[test]
fn parallel_step_is_replayed_whole_and_earlier_steps_are_not() {
    let (url, provider) = start_provider();
    provider.lock().unwrap().fail = vec!["r".into()];
    let mut d = Daemon::new(&url);
    d.create(fan("fan"));
    let run = d.start("fan", Value::Null);
    assert_eq!(d.wait(&run)["status"], "failed");
    provider.lock().unwrap().fail.clear();
    let done = d.resume_and_wait(&run);
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(done["final_state"], json!({"l":"out-l","r":"out-r"}));
    assert_eq!(
        done["receipt"]["resumed_from"]["frontier"],
        json!(["l", "r"])
    );
    assert_eq!(count(&provider, "a"), 1);
    assert_eq!(count(&provider, "r"), 2);
}

#[test]
fn llm_call_budget_is_cumulative_across_resume() {
    let (url, provider) = start_provider();
    provider.lock().unwrap().fail = vec!["b".into()];
    let mut d = Daemon::new(&url);
    d.create(chain("budget"));
    let run = d.start("budget", json!({"max_llm_calls":3}));
    d.wait(&run);
    provider.lock().unwrap().fail.clear();
    // a + failed b used two of three: b fits, c does not.
    let done = d.resume_and_wait(&run);
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(done["budget_exhausted"], "max_llm_calls", "{done}");
    assert_eq!(done["budget_counters"]["llm_calls"], 3);
    assert_eq!(count(&provider, "c"), 0);

    // An explicit new ceiling is the caller's decision, and is recorded.
    let second = done["run_id"].as_str().expect("id").to_owned();
    let refused = d.resume(&second);
    assert_eq!(refused["error_code"], "BUDGET_EXHAUSTED", "{refused}");
    let widened = d.call(
        "graph_run_resume",
        json!({"run_id":second,"budgets":{"max_llm_calls":4}}),
    );
    assert_eq!(widened["ok"], true, "{widened}");
    let finished = d.wait(widened["run_id"].as_str().expect("id"));
    assert_eq!(finished["status"], "completed", "{finished}");
    assert_eq!(finished["budget_counters"]["llm_calls"], 4);
}

#[test]
fn calls_in_flight_at_a_crash_still_count_against_the_budget() {
    let (url, provider) = start_provider();
    provider.lock().unwrap().hang = vec!["b".into()];
    let mut d = Daemon::new(&url);
    d.create(chain("inflight"));
    let run = d.start("inflight", json!({"max_llm_calls":3}));
    wait_for_call(&provider, "b");
    d.crash_and_restart();
    provider.lock().unwrap().hang.clear();
    let done = d.resume_and_wait(&run);
    assert_eq!(done["budget_exhausted"], "max_llm_calls", "{done}");
    assert_eq!(count(&provider, "c"), 0);
}

#[test]
fn node_budget_counts_completed_nodes() {
    let (url, provider) = start_provider();
    provider.lock().unwrap().fail = vec!["c".into()];
    let mut d = Daemon::new(&url);
    d.create(chain("nodes"));
    let run = d.start("nodes", json!({"max_nodes":5}));
    d.wait(&run);
    provider.lock().unwrap().fail.clear();
    let done = d.resume_and_wait(&run);
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(done["budget_counters"]["nodes"], 4);
}

#[test]
fn loop_counter_and_iteration_limit_survive_resume() {
    let (url, provider) = start_provider();
    let mut d = Daemon::new(&url);
    d.create(
        json!({"name":"looped","entry":"a","output_key":"z","max_iterations":10,
        "nodes":[llm("a","request"),
            {"id":"again","type":"loop","config":{"entry":"a","exit":"z","max_iterations":2}},
            llm("z","a")],
        "edges":[{"from":"a","to":"again"},{"from":"again","to":"a"},
            {"from":"again","to":"z"},{"from":"z","to":"END"}]}),
    );
    provider.lock().unwrap().fail = vec!["z".into()];
    let run = d.start("looped", Value::Null);
    assert_eq!(d.wait(&run)["status"], "failed");
    assert_eq!(count(&provider, "a"), 3, "{:?}", calls(&provider));
    provider.lock().unwrap().fail.clear();
    let done = d.resume_and_wait(&run);
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(count(&provider, "a"), 3, "loop must not restart");
}

#[test]
fn completed_and_cancelled_runs_are_not_resumable_and_keep_no_checkpoint() {
    let (url, provider) = start_provider();
    let mut d = Daemon::new(&url);
    d.create(chain("done"));
    let run = d.start("done", Value::Null);
    assert_eq!(d.wait(&run)["status"], "completed");
    assert_eq!(d.resume(&run)["error_code"], "RUN_NOT_RESUMABLE");

    provider.lock().unwrap().hang = vec!["b".into()];
    let cancelled = d.start("done", Value::Null);
    let deadline = Instant::now() + Duration::from_secs(20);
    while count(&provider, "b") < 2 {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    d.call("graph_run_cancel", json!({"run_id":cancelled}));
    assert_eq!(d.wait(&cancelled)["status"], "cancelled");
    assert_eq!(d.resume(&cancelled)["error_code"], "RUN_NOT_RESUMABLE");

    let rows: i64 = d
        .db()
        .query_row("SELECT COUNT(*) FROM step_checkpoints", [], |r| r.get(0))
        .expect("count");
    assert_eq!(rows, 0);
}

#[test]
fn tampered_checkpoint_is_refused_and_nothing_is_called() {
    let (url, provider) = start_provider();
    provider.lock().unwrap().fail = vec!["b".into()];
    let mut d = Daemon::new(&url);
    d.create(chain("tamper"));
    let run = d.start("tamper", Value::Null);
    d.wait(&run);
    let changed = d
        .db()
        .execute(
            "UPDATE step_checkpoints SET payload_json = replace(payload_json, 'out-a', 'evil')
             WHERE run_id = ?1",
            [&run],
        )
        .expect("tamper");
    assert_eq!(changed, 1);
    let before = calls(&provider).len();
    let refused = d.resume(&run);
    assert_eq!(
        refused["error_code"], "CHECKPOINT_INTEGRITY_FAILURE",
        "{refused}"
    );
    assert_eq!(calls(&provider).len(), before);
}

#[test]
fn a_step_that_may_have_run_a_tool_is_not_replayed() {
    let (url, _provider) = start_provider();
    let mut d = Daemon::new(&url);
    d.create(
        json!({"name":"tooly","entry":"t","output_key":"__tool_result__",
        "nodes":[{"id":"t","type":"tool","config":{"python":"/bin/false",
            "receipt_dir": d.root.path().join("tool-receipts")}}],
        "edges":[{"from":"t","to":"END"}]}),
    );
    let run = d.start("tooly", Value::Null);
    assert_eq!(d.wait(&run)["status"], "failed");
    let refused = d.resume(&run);
    assert_eq!(refused["error_code"], "RESUME_UNSAFE_REPLAY", "{refused}");
}

#[test]
fn concurrent_resume_starts_exactly_one_run() {
    let (url, provider) = start_provider();
    provider.lock().unwrap().fail = vec!["b".into()];
    let mut d = Daemon::new(&url);
    d.create(chain("race"));
    let run = d.start("race", Value::Null);
    d.wait(&run);
    provider.lock().unwrap().fail.clear();

    let socket = d.root.path().join("run/mcp.sock");
    let results: Vec<Value> = (0..6)
        .map(|_| {
            let socket = socket.clone();
            let run = run.clone();
            std::thread::spawn(move || {
                let mut proxy = Command::new(env!("CARGO_BIN_EXE_agent-graph-mcp"))
                    .arg("--socket")
                    .arg(socket)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .expect("proxy");
                let mut input = proxy.stdin.take().expect("stdin");
                let mut output = BufReader::new(proxy.stdout.take().expect("stdout"));
                let mut send = |v: Value| writeln!(input, "{v}").expect("write");
                send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}));
                let mut line = String::new();
                output.read_line(&mut line).expect("init");
                send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
                send(json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"graph_run_resume","arguments":{"run_id":run}}}));
                let mut line = String::new();
                output.read_line(&mut line).expect("resume");
                let _ = proxy.kill();
                let _ = proxy.wait();
                serde_json::from_str::<Value>(&line).expect("json")["result"]["structuredContent"]
                    .clone()
            })
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|t| t.join().expect("thread"))
        .collect();
    let accepted: Vec<_> = results.iter().filter(|r| r["ok"] == true).collect();
    assert_eq!(accepted.len(), 1, "{results:?}");
    let new_id = accepted[0]["run_id"].as_str().expect("id").to_owned();
    assert_eq!(d.wait(&new_id)["status"], "completed");
    assert_eq!(count(&provider, "b"), 2);
}

#[test]
fn a_run_waiting_on_approval_is_not_advertised_as_resumable() {
    let (url, _provider) = start_provider();
    let mut d = Daemon::new(&url);
    let created = d.call(
        "graph_create",
        json!({"spec":{"name":"gated","entry":"h","output_key":"__approval_decision__",
            "nodes":[{"id":"h","type":"human_approval",
                "config":{"output_key":"__approval_decision__","prompt_key":"request","audience":["operator"]}}],
            "edges":[{"from":"h","to":"END"}]}}),
    );
    assert_eq!(created["ok"], true, "{created}");
    let run = d.start("gated", Value::Null);
    assert_eq!(d.wait(&run)["status"], "failed");
    assert_eq!(
        d.call("graph_run_get", json!({"run_id":run}))["data"]["resume_available"],
        false
    );
    assert_eq!(d.resume(&run)["error_code"], "RUN_NOT_RESUMABLE");
}

#[test]
fn synchronous_graph_execute_failures_are_resumable() {
    let (url, provider) = start_provider();
    provider.lock().unwrap().fail = vec!["b".into()];
    let mut d = Daemon::new(&url);
    d.create(chain("sync"));
    let failed = d.call(
        "graph_execute",
        json!({"graph_id":"sync","input":{"request":"go"}}),
    );
    let run = failed["run_id"].as_str().expect("run id").to_owned();
    provider.lock().unwrap().fail.clear();
    let done = d.resume_and_wait(&run);
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(count(&provider, "a"), 1);
}

#[test]
fn resume_uses_the_graph_version_the_run_started_with() {
    let (url, provider) = start_provider();
    provider.lock().unwrap().fail = vec!["b".into()];
    let mut d = Daemon::new(&url);
    d.create(chain("versioned"));
    let run = d.start("versioned", Value::Null);
    d.wait(&run);
    let mut changed = chain("versioned");
    changed["nodes"][2] = llm("c", "request");
    changed["nodes"][2]["prompt"] = json!("TAG-changed {request}");
    let replaced = d.call("graph_create", json!({"spec":changed,"overwrite":true}));
    assert_eq!(replaced["ok"], true, "{replaced}");
    provider.lock().unwrap().fail.clear();
    let done = d.resume_and_wait(&run);
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(done["final_state"], "out-c");
    assert_eq!(count(&provider, "changed"), 0, "{:?}", calls(&provider));
}

#[test]
fn a_run_interrupted_before_this_feature_is_reported_not_resumable() {
    let (url, _provider) = start_provider();
    let mut d = Daemon::new(&url);
    d.create(chain("legacy"));
    let run = d.start("legacy", Value::Null);
    d.wait(&run);
    d.db()
        .execute(
            "UPDATE executions SET status = 'interrupted_non_resumable' WHERE run_id = ?1",
            [&run],
        )
        .expect("legacy row");
    assert_eq!(d.resume(&run)["error_code"], "RUN_NOT_RESUMABLE");
}

fn fault(d: &Daemon, name: &str, event: &str, when: &str) {
    d.db()
        .execute_batch(&format!(
            "CREATE TRIGGER {name} BEFORE {event} {when}
             BEGIN SELECT RAISE(ABORT, 'injected'); END;"
        ))
        .expect("trigger");
}

fn step_rows(d: &Daemon) -> i64 {
    d.db()
        .query_row("SELECT COUNT(*) FROM step_checkpoints", [], |r| r.get(0))
        .expect("count")
}

const AFTER_FIRST_STEP: &str =
    "ON step_checkpoints WHEN json_extract(new.payload_json, '$.completed_steps') >= 1";

#[test]
fn an_unwritable_checkpoint_is_dropped_rather_than_left_stale() {
    let (url, provider) = start_provider();
    provider.lock().unwrap().fail = vec!["b".into()];
    let mut d = Daemon::new(&url);
    d.create(chain("unwritable"));
    fault(&d, "no_write", "UPDATE", AFTER_FIRST_STEP);
    fault(&d, "no_insert", "INSERT", AFTER_FIRST_STEP);
    let run = d.start("unwritable", Value::Null);
    assert_eq!(d.wait(&run)["status"], "failed");
    assert_eq!(step_rows(&d), 0);
    assert_eq!(d.resume(&run)["error_code"], "RUN_NOT_RESUMABLE");
}

#[test]
fn a_stale_checkpoint_that_cannot_be_removed_stops_the_run() {
    let (url, provider) = start_provider();
    let mut d = Daemon::new(&url);
    d.create(chain("stale"));
    fault(&d, "no_write", "UPDATE", AFTER_FIRST_STEP);
    fault(&d, "no_delete", "DELETE", "ON step_checkpoints");
    let run = d.start("stale", Value::Null);
    let stopped = d.wait(&run);
    assert_eq!(stopped["status"], "failed", "{stopped}");
    // Nothing may run past a checkpoint that still says it has not.
    assert_eq!(count(&provider, "b"), 0, "{:?}", calls(&provider));
}

#[test]
fn a_cancelled_run_stays_cancelled_when_its_outcome_was_never_saved() {
    let (url, provider) = start_provider();
    provider.lock().unwrap().hang = vec!["b".into()];
    let mut d = Daemon::new(&url);
    d.create(chain("cancelcrash"));
    let run = d.start("cancelcrash", Value::Null);
    wait_for_call(&provider, "b");
    fault(&d, "no_terminal", "INSERT", "ON terminal_receipts");
    assert_eq!(
        d.call("graph_run_cancel", json!({"run_id":run}))["ok"],
        true
    );
    assert_eq!(d.wait(&run)["status"], "cancelled");
    d.db()
        .execute_batch("DROP TRIGGER no_terminal")
        .expect("drop");
    d.crash_and_restart();
    let refused = d.resume(&run);
    assert_eq!(refused["error_code"], "RUN_NOT_RESUMABLE", "{refused}");
    assert_eq!(count(&provider, "b"), 1);
}

#[test]
fn a_finished_run_whose_outcome_was_never_saved_has_nothing_to_resume() {
    let (url, provider) = start_provider();
    let mut d = Daemon::new(&url);
    d.create(chain("unsaved"));
    fault(&d, "no_terminal", "INSERT", "ON terminal_receipts");
    let run = d.start("unsaved", Value::Null);
    assert_eq!(d.wait(&run)["status"], "completed");
    d.db()
        .execute_batch("DROP TRIGGER no_terminal")
        .expect("drop");
    d.crash_and_restart();
    assert_eq!(d.resume(&run)["error_code"], "RUN_NOT_RESUMABLE");
    assert_eq!(count(&provider, "a"), 1);
}

#[test]
fn pre_execution_checkpoint_runs_are_not_step_recorded() {
    let (url, _provider) = start_provider();
    let mut d = Daemon::new(&url);
    d.create(
        json!({"name":"local","entry":"x","nodes":[{"id":"x","type":"passthrough"}],
        "edges":[{"from":"x","to":"END"}]}),
    );
    let started = d.call(
        "graph_run_start",
        json!({"graph_id":"local","input":{},"checkpoint":true}),
    );
    let run = started["run_id"].as_str().expect("run id").to_owned();
    fault(&d, "no_terminal", "INSERT", "ON terminal_receipts");
    let resumed = d.resume(&run);
    assert_eq!(resumed["ok"], true, "{resumed}");
    d.wait(&run);
    assert_eq!(step_rows(&d), 0);
}

#[test]
fn time_spent_in_the_failed_step_counts_against_the_wall_clock_budget() {
    let (url, provider) = start_provider();
    provider.lock().unwrap().hang = vec!["b".into()];
    let mut d = Daemon::new(&url);
    d.create(chain("clock"));
    let run = d.start("clock", json!({"max_wall_clock_ms":700}));
    assert_eq!(d.wait(&run)["budget_exhausted"], "max_wall_clock_ms");
    let refused = d.resume(&run);
    assert_eq!(refused["error_code"], "BUDGET_EXHAUSTED", "{refused}");
    assert_eq!(count(&provider, "b"), 1);
}

#[test]
fn a_checkpoint_written_again_after_a_failed_write_is_current() {
    let (url, provider) = start_provider();
    provider.lock().unwrap().fail = vec!["b".into()];
    let mut d = Daemon::new(&url);
    d.create(chain("healed"));
    fault(&d, "no_write", "UPDATE", AFTER_FIRST_STEP);
    let run = d.start("healed", Value::Null);
    d.wait(&run);
    d.db().execute_batch("DROP TRIGGER no_write").expect("drop");
    provider.lock().unwrap().fail.clear();
    let done = d.resume_and_wait(&run);
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(done["receipt"]["resumed_from"]["frontier"], json!(["b"]));
    assert_eq!(count(&provider, "a"), 1);
}

#[test]
fn a_database_from_before_this_feature_gains_the_table_on_restart() {
    let (url, provider) = start_provider();
    let mut d = Daemon::new(&url);
    d.create(chain("upgrade"));
    let before = d.start("upgrade", Value::Null);
    d.wait(&before);
    // What the previous release leaves behind: current schema version, no table.
    d.db()
        .execute_batch("DROP TABLE step_checkpoints")
        .expect("drop");
    let version = |d: &Daemon| -> (i64, i64) {
        d.db()
            .query_row(
                "SELECT MAX(version), COUNT(*) FROM schema_migrations",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("version")
    };
    let was = version(&d);
    d.crash_and_restart();

    assert_eq!(version(&d), was);
    assert_eq!(
        d.call("graph_run_get", json!({"run_id":before}))["data"]["status"],
        "completed"
    );
    provider.lock().unwrap().fail = vec!["b".into()];
    let failed = d.start("upgrade", Value::Null);
    d.wait(&failed);
    provider.lock().unwrap().fail.clear();
    assert_eq!(d.resume_and_wait(&failed)["status"], "completed");
}
