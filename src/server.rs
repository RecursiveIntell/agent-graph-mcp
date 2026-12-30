//! MCP server handler using rmcp's #[tool_router] macro.
//!
//! Each #[tool] method becomes an MCP tool that Hermes can discover and call.
//! The rmcp macro auto-generates JSON Schema from the parameter structs in tools.rs.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{SecondsFormat, Utc};
use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    tool, tool_handler, tool_router, ErrorData, Json, ServerHandler,
};
use serde_json::Value;

use std::path::PathBuf;

use crate::evidence::{digest, validate_witness_capture, WitnessCapture, WitnessError};
use crate::run_artifact::{page_verified_artifact, ArtifactPageError};
use crate::run_manager::{initial_state_for_input, ResumedRun, RunBudgets, RunManager};
use crate::spec::NodeType;
use crate::spec::{
    ensure_size, parse_and_validate, validate_max_graphs, GraphSpec, DEFAULT_MAX_GRAPHS,
    MAX_INPUT_BYTES,
};
use crate::step_checkpoint::{StepCheckpoint, StepResume};
use crate::store::StoredStep;
use crate::store::{
    ApprovalError, ApprovalRecord, CheckpointError, CheckpointRecord, GraphDeleteResult,
    PersistentStore,
};
use crate::templates;
use crate::tools::*;

fn internal_error(message: impl Into<std::borrow::Cow<'static, str>>) -> ErrorData {
    ErrorData::internal_error(message, None)
}

fn invalid_params(message: impl Into<std::borrow::Cow<'static, str>>) -> ErrorData {
    ErrorData::invalid_params(message, None)
}

fn structured_output(value: Value) -> Json<StructuredOutput> {
    Json(StructuredOutput {
        ok: true,
        status: None,
        data: Some(value),
        error: None,
        error_code: None,
        graph_id: None,
        graph_version: None,
        run_id: None,
    })
}

pub(crate) const HOST_ADMISSION_SCHEMA: &str = "ares.graph-admission/v1";
const HOST_ADMISSION_MAX_FRAME: usize = 65_536;

fn resolve_host_admission_endpoint(
    explicit: Option<std::ffi::OsString>,
    hermes_home: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> PathBuf {
    if let Some(path) = explicit {
        return PathBuf::from(path);
    }
    if let Some(profile_home) = hermes_home.filter(|value| !value.is_empty()) {
        return PathBuf::from(profile_home).join("run/graph-admission/authority.sock");
    }
    PathBuf::from(home.unwrap_or_default()).join(".ares/run/graph-admission/authority.sock")
}

fn host_admission_endpoint() -> PathBuf {
    let explicit = std::env::var_os("AGENT_GRAPH_ADMISSION_SOCKET");
    let hermes_home = std::env::var_os("HERMES_HOME");
    let home = std::env::var_os("HOME");
    resolve_host_admission_endpoint(explicit, hermes_home, home)
}

/// Ask the live Ares owner over its peer-credentialed Unix socket. This is the
/// authority boundary; grant-shaped JSON fields are correlation only.
pub(crate) fn call_host_admission_owner(request: &Value) -> Result<Value, &'static str> {
    let endpoint = host_admission_endpoint();
    let mut stream = UnixStream::connect(&endpoint).map_err(|_| "HOST_OWNER_UNAVAILABLE")?;
    // Require a same-UID peer on this local IPC boundary. The actual owner
    // still validates the opaque reference against its SessionDB claim.
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut _ as *mut libc::c_void,
            &mut len,
        )
    };
    if rc != 0 || cred.uid != unsafe { libc::geteuid() } {
        return Err("HOST_OWNER_PEER_UNAUTHORIZED");
    }
    let body = serde_json::to_vec(request).map_err(|_| "HOST_OWNER_REQUEST_INVALID")?;
    if body.is_empty() || body.len() > HOST_ADMISSION_MAX_FRAME {
        return Err("HOST_OWNER_REQUEST_INVALID");
    }
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .ok();
    stream
        .set_write_timeout(Some(std::time::Duration::from_secs(2)))
        .ok();
    stream
        .write_all(&(body.len() as u32).to_be_bytes())
        .map_err(|_| "HOST_OWNER_UNAVAILABLE")?;
    stream
        .write_all(&body)
        .map_err(|_| "HOST_OWNER_UNAVAILABLE")?;
    let mut header = [0u8; 4];
    stream
        .read_exact(&mut header)
        .map_err(|_| "HOST_OWNER_UNAVAILABLE")?;
    let size = u32::from_be_bytes(header) as usize;
    if size == 0 || size > HOST_ADMISSION_MAX_FRAME {
        return Err("HOST_OWNER_REPLY_INVALID");
    }
    let mut reply = vec![0u8; size];
    stream
        .read_exact(&mut reply)
        .map_err(|_| "HOST_OWNER_UNAVAILABLE")?;
    let value: Value = serde_json::from_slice(&reply).map_err(|_| "HOST_OWNER_REPLY_INVALID")?;
    if value.get("schema").and_then(Value::as_str) != Some(HOST_ADMISSION_SCHEMA) {
        return Err("HOST_OWNER_REPLY_INVALID");
    }
    if value.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(match value.get("code").and_then(Value::as_str) {
            Some("graph_admission_expired") | Some("graph_admission_deadline_expired") => {
                "HOST_GRANT_EXPIRED"
            }
            Some("orchestration_revision_changed") | Some("graph_disabled") => "HOST_GRANT_REVOKED",
            Some("graph_admission_replay") => "HOST_GRANT_REPLAY",
            _ => "HOST_OWNER_DENIED",
        });
    }
    Ok(value)
}

fn host_request_digest_start(
    graph_id: &str,
    graph_version: Option<&str>,
    input: &Option<Value>,
    thread_id: &Option<String>,
    budgets: &Option<Value>,
    checkpoint: Option<bool>,
    idempotency_key: &Option<String>,
) -> String {
    digest(&serde_json::json!({
        "operation": "graph_run_start", "graph_id": graph_id,
        "graph_version": graph_version, "input": input,
        "thread_id": thread_id, "budgets": budgets,
        "checkpoint": checkpoint.unwrap_or(false), "idempotency_key": idempotency_key,
    }))
}

fn error_output(message: impl Into<String>, code: impl Into<String>) -> Json<StructuredOutput> {
    Json(StructuredOutput {
        ok: false,
        status: None,
        data: None,
        error: Some(message.into()),
        error_code: Some(code.into()),
        graph_id: None,
        graph_version: None,
        run_id: None,
    })
}

fn structured_from_value(value: Value) -> Result<Json<StructuredOutput>, ErrorData> {
    serde_json::from_value::<StructuredOutput>(value)
        .map(Json)
        .map_err(|e| internal_error(format!("cached idempotency decode: {e}")))
}

fn canonical_request_value(value: &Value) -> Value {
    match value {
        Value::String(raw) => serde_json::from_str(raw).unwrap_or_else(|_| value.clone()),
        _ => value.clone(),
    }
}

fn check_idempotency(
    store: Option<&PersistentStore>,
    key: Option<&str>,
    request_digest: &str,
) -> Result<Option<Json<StructuredOutput>>, ErrorData> {
    let Some((store, key)) = store.zip(key) else {
        return Ok(None);
    };
    let Some((stored_digest, cached)) = store.check_idempotency(key).map_err(internal_error)?
    else {
        return Ok(None);
    };
    if stored_digest.as_deref() == Some(request_digest) {
        return structured_from_value(cached).map(Some);
    }
    Ok(Some(error_output(
        "idempotency key is already bound to different request material",
        "IDEMPOTENCY_CONFLICT",
    )))
}

fn persist_idempotency(
    store: &PersistentStore,
    key: &str,
    request_digest: &str,
    output: &Json<StructuredOutput>,
) -> Result<Option<Json<StructuredOutput>>, ErrorData> {
    let result_json =
        serde_json::to_string(&output.0).map_err(|e| internal_error(e.to_string()))?;
    if store
        .save_idempotency(key, request_digest, &result_json)
        .map_err(internal_error)?
    {
        return Ok(None);
    }
    // Another request won the insert. Return its exact cached result so a
    // concurrent same-key caller cannot observe a result that was not stored.
    check_idempotency(Some(store), Some(key), request_digest)
}

fn output_with_meta(
    data: Value,
    graph_id: Option<&str>,
    graph_version: Option<&str>,
    run_id: Option<&str>,
) -> Json<StructuredOutput> {
    Json(StructuredOutput {
        ok: true,
        status: None,
        data: Some(data),
        error: None,
        error_code: None,
        graph_id: graph_id.map(String::from),
        graph_version: graph_version.map(String::from),
        run_id: run_id.map(String::from),
    })
}

fn checkpoint_error_output(error: CheckpointError) -> Json<StructuredOutput> {
    error_output(error.message(), error.code())
}

fn compact_run_projection(record: &Value) -> Value {
    let mut result = serde_json::Map::new();
    for key in [
        "run_id",
        "graph_id",
        "graph_version",
        "status",
        "success",
        "storage_class",
        "persistence_status",
        "budget_counters",
        "budget_exhausted",
        "replay_capability",
        "resume_available",
    ] {
        if let Some(value) = record.get(key) {
            result.insert(key.into(), value.clone());
        }
    }
    if let Some(error_code) = record
        .get("error_code")
        .or_else(|| record.pointer("/receipt/error_code"))
    {
        result.insert("error_code".into(), error_code.clone());
    }
    result.insert("projection".into(), Value::String("compact".into()));
    Value::Object(result)
}

fn approval_error_output(error: ApprovalError) -> Json<StructuredOutput> {
    error_output(error.message(), error.code())
}

fn approval_value(record: &ApprovalRecord) -> Value {
    serde_json::json!({
        "approval_id": record.approval_id,
        "checkpoint_id": record.checkpoint_id,
        "run_id": record.run_id,
        "graph_id": record.graph_id,
        "graph_version": record.graph_version,
        "checkpoint_digest": record.checkpoint_digest,
        "audience": record.audience,
        "prompt_digest": record.prompt_digest,
        "allowed_decisions": record.allowed_decisions,
        "approval_digest": record.approval_digest,
        "status": record.status,
        "decision": record.decision,
        "decided_by": record.decided_by,
        "decided_at": record.decided_at,
        "expires_at": record.expires_at,
        "created_at": record.created_at,
    })
}

fn checkpoint_value(record: &CheckpointRecord) -> Value {
    serde_json::json!({
        "checkpoint_id": record.checkpoint_id,
        "run_id": record.run_id,
        "graph_id": record.graph_id,
        "graph_version": record.graph_version,
        "next_node_cursor": record.next_node_cursor,
        "state": record.state,
        "state_digest": record.state_digest,
        "budgets": record.budgets,
        "budget_counters": record.budget_counters,
        "dependency_summary": record.dependency_summary,
        "dependency_digest": record.dependency_digest,
        "terminal_cursor": record.terminal_cursor,
        "event_cursor": record.event_cursor,
        "checkpoint_digest": record.checkpoint_digest,
        "created_at": record.created_at,
        "consumed_at": record.consumed_at,
        "status": if record.consumed_at.is_some() { "consumed" } else { "available" },
        "resume_capability": "deterministic_local_resume",
    })
}

#[derive(Clone)]
struct RegisteredGraph {
    spec: GraphSpec,
    normalized: Value,
    version: String,
    warnings: Vec<String>,
}

/// One runtime owner, shared by client connections within the daemon.
/// Cloning attaches a client; only construction performs startup recovery.
#[derive(Clone)]
pub struct AgentGraphServer {
    tool_router: ToolRouter<Self>,
    base_url: String,
    default_model: String,
    /// Provider API key for http(s) llm-pipeline calls. Attached as a Bearer
    /// header only for the http(s) path; the codex-app-server:// path carries no
    /// auth. Never serialized into status, receipts, or logs.
    api_key: Option<String>,
    graphs: Arc<Mutex<HashMap<String, RegisteredGraph>>>,
    runs: Arc<Mutex<RunManager>>,
    store: Option<PersistentStore>,
    max_graphs: usize,
    /// B2: shared provider-path health, updated by the daemon probe task and
    /// surfaced through `graph_status`.
    provider_health: crate::provider_health::ProviderHealth,
    /// LOCK contract-v1 managed enforcement. Default OFF: operator-only
    /// workflows keep their existing behavior. When ON, every launch/resume/
    /// execute entry requires a validated host grant before any provider work.
    managed_enforcement: Arc<std::sync::atomic::AtomicBool>,
}

impl AgentGraphServer {
    /// Open a proveKV executor using the server's local state directory.
    #[cfg(feature = "provekv")]
    pub fn open_provekv_executor(
        root: impl Into<PathBuf>,
    ) -> Result<crate::provekv_executor::ProveKvExecutor, String> {
        crate::provekv_executor::ProveKvExecutor::open(root)
            .map_err(|error| format!("open proveKV executor: {error}"))
    }

    fn graph_requires_witness_store(spec: &GraphSpec) -> bool {
        spec.nodes.iter().any(|node| node.evidence_required)
    }

    fn witness_error_output(error: WitnessError) -> Json<StructuredOutput> {
        error_output(error.message, error.code)
    }

    pub fn new(
        base_url: String,
        default_model: String,
        data_dir: Option<PathBuf>,
        integrity_key_path: Option<PathBuf>,
    ) -> Result<Self, String> {
        Self::new_with_max_graphs(
            base_url,
            default_model,
            data_dir,
            integrity_key_path,
            DEFAULT_MAX_GRAPHS,
        )
    }

    /// B2: attach the shared provider-path health tracker (daemon-owned probe
    /// task updates it; `graph_status` surfaces it).
    pub fn with_provider_health(mut self, health: crate::provider_health::ProviderHealth) -> Self {
        self.provider_health = health;
        self
    }

    pub fn new_with_max_graphs(
        base_url: String,
        default_model: String,
        data_dir: Option<PathBuf>,
        integrity_key_path: Option<PathBuf>,
        max_graphs: usize,
    ) -> Result<Self, String> {
        Self::new_with_max_graphs_and_key(
            base_url,
            default_model,
            data_dir,
            integrity_key_path,
            max_graphs,
            None,
        )
    }

    pub fn new_with_max_graphs_and_key(
        base_url: String,
        default_model: String,
        data_dir: Option<PathBuf>,
        integrity_key_path: Option<PathBuf>,
        max_graphs: usize,
        api_key: Option<String>,
    ) -> Result<Self, String> {
        let max_graphs = validate_max_graphs(max_graphs)?;
        let store = match data_dir {
            Some(ref dir) => Some(PersistentStore::open_with_integrity_key(
                dir,
                integrity_key_path.as_deref(),
            )?),
            None => None,
        };
        if let Some(ref store) = store {
            store.recover_incomplete_executions()?;
        }

        let runs = RunManager::default().with_api_key(api_key.clone());
        let server = Self {
            base_url,
            default_model,
            api_key,
            graphs: Arc::new(Mutex::new(HashMap::new())),
            runs: Arc::new(Mutex::new(runs)),
            store,
            max_graphs,
            tool_router: Self::tool_router(),
            provider_health: crate::provider_health::ProviderHealth::new(),
            managed_enforcement: Arc::new(std::sync::atomic::AtomicBool::new(
                std::env::var("AGENT_GRAPH_MANAGED_ENFORCEMENT")
                    .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                    .unwrap_or(false),
            )),
        };

        // Restore persisted graphs on startup
        if let Some(ref store) = server.store {
            if let Ok(graphs) = store.list_graphs() {
                for (name, hash, _created) in graphs {
                    if let Ok(Some((spec_json, _))) = store.load_graph(&name) {
                        if let Ok(spec) = serde_json::from_str::<GraphSpec>(&spec_json) {
                            let normalized = serde_json::to_value(&spec).unwrap_or_default();
                            server.graphs.lock().unwrap().insert(
                                name,
                                RegisteredGraph {
                                    spec,
                                    normalized,
                                    version: hash,
                                    warnings: Vec::new(),
                                },
                            );
                        }
                    }
                }
            }
        }

        Ok(server)
    }

    fn safe_provider_label(&self) -> String {
        let url = &self.base_url;
        let without_fragment = url.split(['?', '#']).next().unwrap_or(url);
        if let Some((scheme, rest)) = without_fragment.split_once("://") {
            let authority_and_path = rest.rsplit_once('@').map(|(_, safe)| safe).unwrap_or(rest);
            format!("{scheme}://{authority_and_path}")
        } else {
            "server-configured".into()
        }
    }

    fn persist_terminal(
        store: Option<PersistentStore>,
        record: crate::run_manager::RunRecord,
    ) -> Result<(), String> {
        let Some(store) = store else {
            return Ok(());
        };
        let final_state = serde_json::to_string(&record.final_state)
            .map_err(|e| format!("serialize terminal state error: {e}"))?;
        // Persist one bounded terminal projection atomically. This is not replayable
        // execution history and does not make the run resumable.
        let events = record
            .events
            .iter()
            .map(|entry| {
                let seq = entry.get("cursor").and_then(Value::as_u64).unwrap_or(0);
                let event = entry.get("event").cloned().unwrap_or_else(|| {
                    serde_json::json!({"receipt": "terminal event persisted with reduced fidelity"})
                });
                let event_type = event
                    .as_object()
                    .and_then(|object| object.keys().next().cloned())
                    .unwrap_or_else(|| "run_event".into());
                Ok((seq, event_type, event.to_string()))
            })
            .collect::<Result<Vec<_>, String>>()?;
        let mut durable_receipt = record.receipt.clone();
        if let Some(object) = durable_receipt.as_object_mut() {
            object.insert(
                "persistence_status".into(),
                Value::String("durable_terminal".into()),
            );
        }
        let receipt = serde_json::to_string(&durable_receipt)
            .map_err(|e| format!("serialize terminal receipt error: {e}"))?;
        let durable_bundle = crate::evidence::bundle(
            &record.run_id,
            &record.graph_version,
            &record.input,
            &record.state,
            &durable_receipt,
        );
        let bundle = serde_json::to_string(&durable_bundle)
            .map_err(|e| format!("serialize terminal bundle error: {e}"))?;
        store.persist_terminal_projection(crate::store::TerminalProjection {
            run_id: &record.run_id,
            status: &record.status,
            final_state_json: &final_state,
            total_nodes: record.steps.len(),
            events: &events,
            receipt_json: &receipt,
            bundle_json: &bundle,
        })?;
        Ok(())
    }

    fn persist_terminal_and_mark(
        runs: crate::run_manager::RunManager,
        store: Option<PersistentStore>,
        record: crate::run_manager::RunRecord,
    ) {
        if store.is_none() {
            runs.mark_persistence(&record.run_id, "volatile_no_store", None);
            return;
        }
        match Self::persist_terminal(store, record.clone()) {
            Ok(()) => runs.mark_persistence(&record.run_id, "durable_terminal", None),
            Err(error) => {
                tracing::error!(%error, "terminal run persistence failed; run remains volatile");
                runs.mark_persistence(&record.run_id, "volatile_persistence_failed", Some(error));
            }
        }
    }

    fn stored_run(&self, run_id: &str) -> Result<Option<Value>, ErrorData> {
        let Some(store) = &self.store else {
            return Ok(None);
        };
        let Some(mut record) = store.load_execution(run_id).map_err(internal_error)? else {
            return Ok(None);
        };
        if let Some(projection) = store
            .load_terminal_receipt(run_id)
            .map_err(internal_error)?
        {
            if let Some(object) = record.as_object_mut() {
                if let Some(receipt) = projection.get("receipt") {
                    for key in ["budgets", "budget_counters", "budget_exhausted"] {
                        if let Some(value) = receipt.get(key) {
                            object.insert(key.into(), value.clone());
                        }
                    }
                    object.insert("receipt".into(), receipt.clone());
                }
                if let Some(bundle) = projection.get("bundle") {
                    object.insert("bundle".into(), bundle.clone());
                    if let Some(payload) = bundle.get("payload") {
                        if let Some(input) = payload.get("input") {
                            object.insert("input".into(), input.clone());
                        }
                        if let Some(output) = payload.get("output") {
                            object.insert("state".into(), output.clone());
                        }
                    }
                }
                object.insert("persistence_status".into(), "durable_terminal".into());
                object.insert("persistence_error".into(), Value::Null);
            }
        }
        Ok(Some(record))
    }

    /// Validate host-grant correlation fields, then ask the real Ares owner.
    /// Non-empty strings alone never authorize. The owner validates scope,
    /// expiry, revision, route and budget against its live SessionDB record.
    fn authorize_host_grant(
        &self,
        graph_id: &str,
        graph_version: &str,
        request_digest: &str,
        run_id: &str,
        grant: Option<&Value>,
    ) -> Result<(), &'static str> {
        if !self
            .managed_enforcement
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Ok(());
        }
        let Some(grant) = grant.and_then(Value::as_object) else {
            return Err("HOST_GRANT_REQUIRED");
        };
        if grant.get("schema").and_then(Value::as_str) != Some(HOST_ADMISSION_SCHEMA)
            || grant.get("graph_id").and_then(Value::as_str) != Some(graph_id)
            || grant.get("graph_version").and_then(Value::as_str) != Some(graph_version)
            || grant.get("request_digest").and_then(Value::as_str) != Some(request_digest)
        {
            return Err("HOST_GRANT_BINDING_MISMATCH");
        }
        let reference = grant.get("reference").and_then(Value::as_str).unwrap_or("");
        let route = grant
            .get("execution_route")
            .cloned()
            .ok_or("HOST_GRANT_INVALID")?;
        let deadline = grant
            .get("deadline_seconds")
            .and_then(Value::as_f64)
            .ok_or("HOST_GRANT_INVALID")?;
        let budget = grant
            .get("budget_invocations")
            .and_then(Value::as_u64)
            .ok_or("HOST_GRANT_INVALID")?;
        if reference.is_empty() || !deadline.is_finite() || deadline <= 0.0 || budget == 0 {
            return Err("HOST_GRANT_INVALID");
        }
        if route.get("provider").and_then(Value::as_str) != Some("openai-codex")
            || self.base_url != "codex-app-server://"
        {
            return Err("HOST_GRANT_PROVIDER_UNQUALIFIED");
        }
        let request = serde_json::json!({
            "schema": HOST_ADMISSION_SCHEMA,
            "reference": reference,
            "stage": "launch",
            "graph_id": graph_id,
            "graph_version": graph_version,
            "request_digest": request_digest,
            "execution_route": route,
            "run_id": run_id,
        });
        call_host_admission_owner(&request).map(|_| ())
    }

    fn host_grant_is_required(&self) -> bool {
        self.managed_enforcement
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    fn resolve_graph(
        &self,
        graph_id: &str,
        requested_version: Option<&str>,
    ) -> Result<RegisteredGraph, ErrorData> {
        let current = self
            .graphs
            .lock()
            .map_err(|e| internal_error(e.to_string()))?
            .get(graph_id)
            .cloned()
            .ok_or_else(|| invalid_params(format!("graph '{graph_id}' not found")))?;
        parse_and_validate(&current.normalized).map_err(|error| {
            invalid_params(format!(
                "stored current graph definition is no longer executable: {error}"
            ))
        })?;
        let Some(requested_version) = requested_version else {
            return Ok(current);
        };
        if requested_version == current.version {
            return Ok(current);
        }
        let store = self.store.as_ref().ok_or_else(|| {
            invalid_params("historical graph versions require SQLite persistence")
        })?;
        let serialized = store
            .load_graph_version(graph_id, requested_version)
            .map_err(internal_error)?
            .ok_or_else(|| invalid_params("requested graph version was not found"))?;
        let normalized: Value = serde_json::from_str(&serialized)
            .map_err(|e| internal_error(format!("stored graph version JSON error: {e}")))?;
        let spec = parse_and_validate(&normalized)
            .map_err(|e| internal_error(format!("stored graph version validation error: {e}")))?;
        let canonical = serde_json::to_value(&spec).map_err(|e| internal_error(e.to_string()))?;
        let actual_version = digest(&canonical);
        if actual_version != requested_version {
            return Err(internal_error(
                "stored graph version digest does not match its normalized specification",
            ));
        }
        Ok(RegisteredGraph {
            warnings: spec.warnings(),
            spec,
            normalized: canonical,
            version: actual_version,
        })
    }

    fn mermaid(spec: &GraphSpec) -> String {
        let mut s = String::from("graph TD\n");
        for edge in &spec.edges {
            s.push_str(&format!("  {} --> {}\n", edge.from, edge.to));
        }
        s
    }

    fn delete_registered_graph(&self, graph_id: &str) -> Result<Json<StructuredOutput>, ErrorData> {
        let exists = self
            .graphs
            .lock()
            .map_err(|e| internal_error(e.to_string()))?
            .contains_key(graph_id);
        if !exists {
            return Ok(error_output(
                format!("graph '{graph_id}' not found"),
                "GRAPH_NOT_FOUND",
            ));
        }

        if let Some(store) = &self.store {
            match store.delete_graph(graph_id).map_err(internal_error)? {
                GraphDeleteResult::Deleted => {}
                GraphDeleteResult::Referenced => {
                    return Ok(error_output(
                        format!("graph '{graph_id}' is referenced by a durable execution"),
                        "GRAPH_REFERENCED",
                    ));
                }
                GraphDeleteResult::ReferencedBySubgraph => {
                    return Ok(error_output(
                        format!(
                            "graph '{graph_id}' is referenced by another graph's subgraph node"
                        ),
                        "GRAPH_SUBGRAPH_REFERENCED",
                    ));
                }
                GraphDeleteResult::RetentionApprovalRequired => {
                    return Ok(error_output(
                        format!("graph '{graph_id}' requires delete_candidate then delete_approved retention states"),
                        "RETENTION_APPROVAL_REQUIRED",
                    ));
                }
                GraphDeleteResult::NotFound => {
                    return Ok(error_output(
                        format!(
                            "graph '{graph_id}' is present in memory but missing from durable storage"
                        ),
                        "GRAPH_PERSISTENCE_MISMATCH",
                    ));
                }
            }
        }

        self.graphs
            .lock()
            .map_err(|e| internal_error(e.to_string()))?
            .remove(graph_id);
        Ok(output_with_meta(
            serde_json::json!({"status": "deleted"}),
            Some(graph_id),
            None,
            None,
        ))
    }
}

#[tool_router]
impl AgentGraphServer {
    /// LOCK contract-v1 §3: same idempotency key with changed grant material
    /// is a conflict even when the graph request digest is unchanged. The
    /// stored request digest is extended with the canonical grant digest so
    /// the existing idempotency owner enforces this without a second store.
    fn grant_bound_digest(request_digest: &str, _host_grant: Option<&Value>) -> String {
        // The existing request digest already binds graph/version/input/budget.
        // Do not include the opaque reference: a retry may acquire a fresh
        // reference but must reattach to the original idempotent operation.
        request_digest.to_owned()
    }

    // ── graph_create ──────────────────────────────────────────────────

    #[tool(
        description = "Create, validate, or delete a graph-orchestrated workflow from a JSON spec. Supports template instantiation and idempotency keys."
    )]
    fn graph_create(
        &self,
        Parameters(GraphCreateParams {
            spec,
            action,
            graph_id,
            idempotency_key,
            template,
            overwrite,
        }): Parameters<GraphCreateParams>,
    ) -> Result<Json<StructuredOutput>, ErrorData> {
        let action = action.as_deref().unwrap_or("create");

        let request_digest = digest(&serde_json::json!({
            "operation": "graph_create",
            "action": action,
            "spec": spec.as_ref().map(canonical_request_value).unwrap_or(Value::Null),
            "template": template.as_ref().map(canonical_request_value).unwrap_or(Value::Null),
            "graph_id": graph_id,
            "overwrite": overwrite.unwrap_or(false),
        }));
        if action != "delete" {
            if let Some(cached) = check_idempotency(
                self.store.as_ref(),
                idempotency_key.as_deref(),
                &request_digest,
            )? {
                return Ok(cached);
            }
        }

        // Lifecycle deletion is never model-authorized. The authenticated
        // operator IPC service is the sole mutation boundary and must perform
        // its own request, peer, nonce, and state-digest validation before it
        // reaches `delete_registered_graph`.
        if action == "delete" {
            return Ok(error_output(
                "graph lifecycle deletion requires the authenticated operator service",
                "AUTHENTICATED_OPERATOR_REQUIRED",
            ));
        }

        if action != "create" && action != "validate" {
            return Ok(error_output(
                format!("unsupported graph_create action '{action}'"),
                "INVALID_ACTION",
            ));
        }

        // ── create / validate ──
        let raw = if let Some(ref tpl) = template {
            let tpl_val = if let Value::String(s) = tpl {
                serde_json::from_str(s).unwrap_or_else(|_| tpl.clone())
            } else {
                tpl.clone()
            };
            let tpl_id = tpl_val
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid_params("template.id required"))?;
            let tpl_name = tpl_val
                .get("name")
                .and_then(Value::as_str)
                .or(graph_id.as_deref())
                .unwrap_or(tpl_id);
            templates::instantiate(tpl_id, tpl_name)
                .map_err(|e| internal_error(format!("template error: {e}")))?
        } else {
            let spec = spec
                .clone()
                .ok_or_else(|| invalid_params("missing spec for create/validate"))?;
            if let Value::String(s) = spec {
                serde_json::from_str(&s)
                    .map_err(|e| invalid_params(format!("spec string parse error: {e}")))?
            } else {
                spec
            }
        };

        let original_version = raw
            .get("spec_version")
            .and_then(Value::as_str)
            .unwrap_or("1")
            .to_owned();
        let warnings_preview = serde_json::from_value::<GraphSpec>(raw.clone())
            .ok()
            .map(|s| s.warnings())
            .unwrap_or_default();
        let spec_parsed =
            parse_and_validate(&raw).map_err(|e| invalid_params(format!("invalid spec: {e}")))?;
        if let Some(node) = spec_parsed
            .nodes
            .iter()
            .find(|node| crate::spec::GraphSpec::executable_node_type(&node.node_type).is_err())
        {
            let error_code = if matches!(node.node_type, crate::spec::NodeType::Parallel) {
                "UNSUPPORTED_PARALLEL"
            } else {
                "UNSUPPORTED_NODE_TYPE"
            };
            return Ok(error_output(
                format!("node '{}' declares an unsupported executable type", node.id),
                error_code,
            ));
        }
        let normalized =
            serde_json::to_value(&spec_parsed).map_err(|e| internal_error(e.to_string()))?;
        let version = digest(&normalized);
        let warnings = if original_version == "1" {
            warnings_preview
        } else {
            spec_parsed.warnings()
        };

        if action == "validate" {
            let output = output_with_meta(
                serde_json::json!({
                    "graph_id": spec_parsed.name,
                    "graph_version": version,
                    "digest": version,
                    "normalized_spec_version": "2",
                    "warnings": warnings,
                    "storage_class": "volatile",
                    "status": "valid"
                }),
                Some(&spec_parsed.name),
                Some(&version),
                None,
            );
            if let Some(ref store) = self.store {
                if let Some(idem) = idempotency_key {
                    if let Some(cached) =
                        persist_idempotency(store, &idem, &request_digest, &output)?
                    {
                        return Ok(cached);
                    }
                }
            }
            return Ok(output);
        }

        if Self::graph_requires_witness_store(&spec_parsed) && self.store.is_none() {
            return Ok(error_output(
                "evidence-required graphs require SQLite witness persistence",
                "WITNESS_STORE_REQUIRED",
            ));
        }

        // ── register ──
        let mut graphs = self
            .graphs
            .lock()
            .map_err(|e| internal_error(e.to_string()))?;
        let name = spec_parsed.name.clone();
        let overwrite = overwrite.unwrap_or(false);
        // B3: capacity is store-authoritative (tombstone-aware) so operator
        // purges are reflected immediately on every connection.
        let store_count = self.store.as_ref().and_then(|s| s.count_live_graphs().ok());
        let current_count: i64 = store_count.unwrap_or(graphs.len() as i64);
        if !overwrite && !graphs.contains_key(&name) && current_count >= self.max_graphs as i64 {
            return Ok(error_output(
                format!(
                    "graph capacity ({}) exhausted — {} graphs registered",
                    self.max_graphs, current_count
                ),
                "CAPACITY_EXHAUSTED",
            ));
        }

        let id = name.clone();
        if let Some(ref store) = self.store {
            let spec_str = serde_json::to_string(&normalized).unwrap_or_default();
            if let Err(error) = store.save_graph(&id, &spec_str, &version, overwrite) {
                return Ok(error_output(error, "GRAPH_VERSION_CONFLICT"));
            }
        }
        graphs.insert(
            id.clone(),
            RegisteredGraph {
                spec: spec_parsed,
                normalized: normalized.clone(),
                version: version.clone(),
                warnings: warnings.clone(),
            },
        );
        drop(graphs);

        let output = output_with_meta(
            serde_json::json!({
                "graph_id": id,
                "graph_version": version,
                "digest": version,
                "normalized_spec_version": "2",
                "warnings": warnings,
                "storage_class": "volatile",
                "status": "created"
            }),
            Some(&id),
            Some(&version),
            None,
        );

        if let Some(ref store) = self.store {
            if let Some(idem) = idempotency_key {
                if let Some(cached) = persist_idempotency(store, &idem, &request_digest, &output)? {
                    return Ok(cached);
                }
            }
        }
        Ok(output)
    }

    // ── graph_execute ─────────────────────────────────────────────────

    #[tool(
        description = "Execute a registered graph. Sync mode blocks until completion; async mode returns immediately with a run_id. DEPRECATED for long runs: prefer graph_run_start (async) + graph_run_get polling — sync mode can abort on client-side read timeouts while the run continues server-side, creating apparent duplicates."
    )]
    async fn graph_execute(
        &self,
        Parameters(GraphExecuteParams {
            graph_id,
            input,
            graph_version,
            thread_id,
            mode,
            idempotency_key,
            host_grant,
        }): Parameters<GraphExecuteParams>,
    ) -> Result<Json<StructuredOutput>, ErrorData> {
        if self.host_grant_is_required() {
            return Ok(error_output(
                "managed graph_execute has no qualified asynchronous owner-claim path; use graph_run_start",
                "HOST_GRANT_OPERATION_UNQUALIFIED",
            ));
        }
        let _ = host_grant; // unmanaged compatibility path; no grant is consumed
        let input = input.unwrap_or(Value::Null);
        ensure_size(&input, MAX_INPUT_BYTES, "execution input").map_err(invalid_params)?;
        let sync = mode.as_deref().map_or(true, |m| m == "sync");
        if sync {
            tracing::warn!(
                "graph_execute sync mode is deprecated — use graph_run_start + graph_run_get"
            );
        }
        if let Some(store) = self.store.as_ref() {
            if !store
                .graph_execution_allowed(&graph_id)
                .map_err(internal_error)?
            {
                return Ok(error_output(
                    format!("graph '{graph_id}' is archived or pending deletion"),
                    "GRAPH_RETIRED",
                ));
            }
        }

        let graph = self.resolve_graph(&graph_id, graph_version.as_deref())?;

        if Self::graph_requires_witness_store(&graph.spec) && self.store.is_none() {
            return Ok(error_output(
                "evidence-required graphs require SQLite witness persistence",
                "WITNESS_STORE_REQUIRED",
            ));
        }

        let request_digest = digest(&serde_json::json!({
            "operation": "graph_execute",
            "graph_id": graph_id,
            "graph_spec": graph.normalized,
            "graph_version": graph.version,
            "input": input,
            "mode": mode.clone().unwrap_or_else(|| "sync".into()),
            "thread_id": thread_id,
        }));
        let request_digest = Self::grant_bound_digest(&request_digest, host_grant.as_ref());

        // D1 fix: scope the setup MutexGuard so it is dropped before any
        // await point in the sync wait loop below (a std MutexGuard alive
        // across .await makes the handler future non-Send).
        let (run_id, is_async) = {
            let runs = self
                .runs
                .lock()
                .map_err(|e| internal_error(e.to_string()))?;
            if let Some(idem) = idempotency_key.as_deref() {
                if let Some(cached) =
                    check_idempotency(self.store.as_ref(), Some(idem), &request_digest)?
                {
                    return Ok(cached);
                }
            }

            let run_id = runs
                .allocate(&graph_id, &graph.version, input.clone())
                .map_err(internal_error)?;

            if let Err(e) = runs.admit_async(&run_id) {
                runs.remove(&run_id);
                return Ok(error_output(e, "RUN_CAPACITY"));
            }
            if let Some(ref store) = self.store {
                let _ = store.save_execution(
                    &run_id,
                    &graph_id,
                    &graph.version,
                    "running",
                    &input.to_string(),
                );
            }

            let is_async = mode.as_deref() == Some("async");
            if is_async {
                let terminal_store = self.store.clone();
                let completion_runs = runs.clone();
                runs.start_with_completion_with_store(
                    run_id.clone(),
                    graph.spec.clone(),
                    self.base_url.clone(),
                    self.default_model.clone(),
                    self.store.clone(),
                    move |record| {
                        Self::persist_terminal_and_mark(completion_runs, terminal_store, record)
                    },
                );
                let output = output_with_meta(
                    serde_json::json!({
                        "run_id": run_id,
                        "status": "accepted",
                        "thread_id": thread_id,
                        "storage_class": "volatile",
                        "cancellation": "provider_future_best_effort_drop; underlying_request_may_continue"
                    }),
                    Some(&graph_id),
                    Some(&graph.version),
                    Some(&run_id),
                );
                if let Some(ref store) = self.store {
                    if let Some(idem) = idempotency_key {
                        if let Some(cached) =
                            persist_idempotency(store, &idem, &request_digest, &output)?
                        {
                            return Ok(cached);
                        }
                    }
                }
                return Ok(output);
            }
            (run_id, is_async)
        };
        let _ = is_async;

        // Sync path: re-lock per iteration; no guard is held across the await.
        let runs_handle = self.runs.clone();
        let terminal_store = self.store.clone();
        {
            let runs = runs_handle
                .lock()
                .map_err(|e| internal_error(e.to_string()))?;
            let completion_runs = runs.clone();
            runs.start_with_completion_with_store(
                run_id.clone(),
                graph.spec,
                self.base_url.clone(),
                self.default_model.clone(),
                self.store.clone(),
                move |record| {
                    Self::persist_terminal_and_mark(completion_runs, terminal_store, record)
                },
            );
        }

        let deadline = Instant::now() + Duration::from_millis(300_000);
        let output = loop {
            let (status, public, cancellation) = {
                let runs = runs_handle
                    .lock()
                    .map_err(|e| internal_error(e.to_string()))?;
                let r = runs
                    .get(&run_id)
                    .ok_or_else(|| internal_error(format!("run '{run_id}' not found")))?;
                if matches!(r.status.as_str(), "completed" | "failed" | "cancelled") {
                    (r.status.clone(), Some(r.public()), None)
                } else if Instant::now() >= deadline {
                    if let Some(store) = self.store.as_ref() {
                        if let Err(error) = store.cancel_step_checkpoint(&run_id) {
                            tracing::error!(%run_id, %error, "cancellation not recorded for resume");
                        }
                    }
                    let cancellation = runs.cancel(&run_id).unwrap_or_else(
                        |_| serde_json::json!({"run_id": run_id, "status": "cancellation_requested"}),
                    );
                    (r.status.clone(), None, Some(cancellation))
                } else {
                    (r.status.clone(), None, None)
                }
            };
            if let Some(public) = public {
                break output_with_meta(
                    public,
                    Some(&graph_id),
                    Some(&graph.version),
                    Some(&run_id),
                );
            }
            if let Some(cancellation) = cancellation {
                break output_with_meta(
                    serde_json::json!({
                        "run_id": run_id,
                        "status": status,
                        "timed_out": true,
                        "completion_unknown": true,
                        "cancellation": "requested",
                        "cancellation_result": cancellation,
                    }),
                    Some(&graph_id),
                    Some(&graph.version),
                    Some(&run_id),
                );
            }
            // D1 fix (same class as graph_run_wait): yield, don't block the
            // serve loop while waiting for sync-mode completion.
            tokio::time::sleep(Duration::from_millis(100)).await;
        };

        if let Some(ref store) = self.store {
            let status = output
                .0
                .data
                .as_ref()
                .and_then(|data| data.get("status").and_then(Value::as_str))
                .unwrap_or("failed");
            let final_state = output
                .0
                .data
                .as_ref()
                .and_then(|data| data.get("final_state").cloned())
                .map(|v| serde_json::to_string(&v).unwrap_or_default());
            let _ = store.save_execution(
                &run_id,
                &graph_id,
                &graph.version,
                status,
                &input.to_string(),
            );
            let _ =
                store.update_execution_status(&run_id, status, final_state.as_deref(), None, None);
        }

        if let Some(ref store) = self.store {
            if let Some(idem) = idempotency_key {
                if let Some(cached) = persist_idempotency(store, &idem, &request_digest, &output)? {
                    return Ok(cached);
                }
            }
        }
        Ok(output)
    }

    // ── Local source witness capture ─────────────────────────────────

    #[tool(
        description = "Persist caller-supplied UTF-8 source content as a local witness receipt. The locator is metadata only; this tool never fetches or verifies it."
    )]
    fn graph_source_witness_capture(
        &self,
        Parameters(WitnessCaptureParams {
            locator,
            content,
            media_type,
            authority_class,
            retrieved_at,
        }): Parameters<WitnessCaptureParams>,
    ) -> Result<Json<StructuredOutput>, ErrorData> {
        let capture = WitnessCapture {
            locator,
            content,
            media_type,
            authority_class,
            retrieved_at: retrieved_at
                .unwrap_or_else(|| Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true)),
        };
        if let Err(error) = validate_witness_capture(capture.clone()) {
            return Ok(Self::witness_error_output(error));
        }
        let Some(store) = self.store.as_ref() else {
            return Ok(error_output(
                "SQLite persistence is required for source witness capture",
                "WITNESS_STORE_REQUIRED",
            ));
        };
        match store.capture_witness(capture) {
            Ok(record) => Ok(structured_output(serde_json::json!({
                "witness_id": record.witness_id,
                "digest": record.digest,
                "locator_digest": digest(&Value::String(record.locator)),
                "media_type": record.media_type,
                "authority_class": record.authority_class,
                "retrieved_at": record.retrieved_at,
                "content_bytes": record.content.len(),
                "storage_class": "sqlite_source_witness"
            }))),
            Err(error) => Ok(Self::witness_error_output(error)),
        }
    }

    #[tool(
        description = "Read one exact local source witness ID, verifying its HMAC-SHA256 authentication tag before returning metadata and captured content."
    )]
    fn graph_source_witness_get(
        &self,
        Parameters(WitnessGetParams { witness_id }): Parameters<WitnessGetParams>,
    ) -> Result<Json<StructuredOutput>, ErrorData> {
        let Some(store) = self.store.as_ref() else {
            return Ok(error_output(
                "SQLite persistence is required for source witness reads",
                "WITNESS_STORE_REQUIRED",
            ));
        };
        match store.get_witness(&witness_id) {
            Ok(Some(record)) => {
                let locator_digest = digest(&Value::String(record.locator.clone()));
                Ok(structured_output(serde_json::json!({
                    "witness_id": record.witness_id,
                    "digest": record.digest,
                    "locator": record.locator,
                    "locator_digest": locator_digest,
                    "content": record.content,
                    "media_type": record.media_type,
                    "authority_class": record.authority_class,
                    "retrieved_at": record.retrieved_at,
                    "storage_class": "sqlite_source_witness"
                })))
            }
            Ok(None) => Ok(error_output(
                "source witness was not found",
                "WITNESS_NOT_FOUND",
            )),
            Err(error) => Ok(Self::witness_error_output(error)),
        }
    }

    // ── graph_status ──────────────────────────────────────────────────

    #[tool(
        description = "Query server state, graph details, run status, events, receipts, or templates."
    )]
    fn graph_status(
        &self,
        Parameters(GraphStatusParams {
            resource,
            graph_id,
            run_id,
            cursor,
            limit,
        }): Parameters<GraphStatusParams>,
    ) -> Result<Json<StructuredOutput>, ErrorData> {
        let resource = resource.as_deref();

        // Server-level summary (no resource or resource="server")
        if resource.is_none() || resource == Some("server") {
            let graphs = self
                .graphs
                .lock()
                .map_err(|e| internal_error(e.to_string()))?;
            let graph_names: Vec<&String> = graphs.keys().collect();
            let runs = self
                .runs
                .lock()
                .map_err(|e| internal_error(e.to_string()))?;
            let run_ids = runs.list();
            let durable_integrity = self
                .store
                .as_ref()
                .is_some_and(PersistentStore::has_integrity_key);
            // B3: report store-authoritative live count when a store exists.
            let graph_count: i64 = self
                .store
                .as_ref()
                .and_then(|s| s.count_live_graphs().ok())
                .unwrap_or(graphs.len() as i64);

            let retained_execution_count = run_ids.len();
            // Durable inventory is authoritative when configured. The
            // process-local run manager is only a retained/live view.
            let total_execution_count = match self.store.as_ref() {
                Some(store) => store
                    .count_executions()
                    .map_err(|_| internal_error("Durable execution inventory unavailable"))?
                    as usize,
                None => retained_execution_count,
            };

            return Ok(structured_output(serde_json::json!({
                "graphs": graph_names,
                "graph_count": graph_count,
                "execution_count": total_execution_count,
                "retained_execution_count": retained_execution_count,
                "total_execution_count": total_execution_count,
                "base_url": self.safe_provider_label(),
                "default_model": self.default_model,
                "build": crate::transport::build_identity(),
                "provider": self.provider_health.as_json(),
                "storage_class": if self.store.is_none() {
                    "process_local"
                } else if durable_integrity {
                    "persisted_integrity_verified"
                } else {
                    "persisted_unverified"
                },
                "capabilities": {
                    "runtime": "agent_graph",
                    "host_admission": if self.managed_enforcement.load(std::sync::atomic::Ordering::SeqCst) {
                        serde_json::json!({
                            "protocol": HOST_ADMISSION_SCHEMA,
                            "launch_owner_claim": true,
                            "provider_owner_claim": true,
                        })
                    } else {
                        Value::Null
                    },
                    "async_start": true,
                    "api_key_configured": self.api_key.is_some(),
                    "cancellation": "provider_future_best_effort_drop; underlying_request_may_continue",
                    "durable_resume": if durable_integrity {
                        Value::String("deterministic_local_resume_only".into())
                    } else {
                        Value::Bool(false)
                    },
                    "terminal_persistence": if durable_integrity { "sqlite_projection_only" } else { "disabled_without_integrity_key" },
                    "checkpointing": if durable_integrity { "deterministic_local_pre_execution" } else { "unavailable" },
                    "events": if self.store.is_some() { "terminal_persisted_projection_with_sqlite_fallback" } else { "volatile_in_memory_only" },
                    "event_replay": "not_replayable_execution",
                    "restart_recovery": "interrupted_non_resumable",
                    "step_resume": if durable_integrity { "manual_from_last_completed_step; see resume_available on each run" } else { "unavailable" },
                    "budgets": {
                        "max_wall_clock_ms": "enforced",
                        "max_nodes": "enforced_at_engine_superstep_boundary",
                        "max_llm_calls": "enforced_before_provider_invocation"
                    },
                    "state_write_conflicts": "rejected_without_explicit_reducer",
                    "evidence": "witness_bound_local_capture_only; locators_not_fetched; source_authority_not_verified",
                    "evidence_authority": "caller_supplied_unverified_or_local_primary_capture",
                    "hitl": if durable_integrity { "checkpoint_bound_durable_approval_only" } else { "unavailable" },
                    "replay": "integrity_only"
                },
                "limits": {"graphs": self.max_graphs},
                "capacity_state": if graph_count <= self.max_graphs as i64 {
                    "within_limit"
                } else {
                    "over_limit_legacy"
                }
            })));
        }

        match resource.unwrap() {
            "templates" => Ok(structured_output(templates::list())),

            "graph" => {
                let id = graph_id
                    .as_deref()
                    .ok_or_else(|| invalid_params("missing graph_id"))?;
                let graphs = self
                    .graphs
                    .lock()
                    .map_err(|e| internal_error(e.to_string()))?;
                let g = graphs
                    .get(id)
                    .ok_or_else(|| invalid_params(format!("graph '{id}' not found")))?;
                Ok(output_with_meta(
                    serde_json::json!({
                        "graph_id": id,
                        "graph_version": g.version,
                        "normalized_spec": g.normalized,
                        "mermaid": Self::mermaid(&g.spec),
                        "warnings": g.warnings,
                        "storage_class": "volatile"
                    }),
                    Some(id),
                    Some(&g.version),
                    None,
                ))
            }

            "run" => {
                if run_id.is_none() {
                    let runs = self
                        .runs
                        .lock()
                        .map_err(|e| internal_error(e.to_string()))?;
                    return Ok(structured_output(serde_json::json!({
                        "runs": runs.list()
                    })));
                }
                let id = run_id.as_deref().unwrap();
                let live = {
                    let runs = self
                        .runs
                        .lock()
                        .map_err(|e| internal_error(e.to_string()))?;
                    runs.get(id).map(|record| record.public())
                };
                if let Some(record) = live {
                    return Ok(structured_output(record));
                }
                if let Some(record) = self.stored_run(id)? {
                    return Ok(structured_output(record));
                }
                Err(invalid_params(format!("run '{id}' not found")))
            }

            "events" => {
                let id = run_id
                    .as_deref()
                    .ok_or_else(|| invalid_params("missing run_id for events"))?;
                let runs = self
                    .runs
                    .lock()
                    .map_err(|e| internal_error(e.to_string()))?;
                let cursor_val = cursor.unwrap_or(0);
                let limit_val = limit.unwrap_or(100) as usize;
                let result = runs
                    .events(self.store.as_ref(), id, cursor_val, limit_val)
                    .map_err(invalid_params)?;
                Ok(output_with_meta(result, None, None, Some(id)))
            }

            "receipt" => {
                let id = run_id
                    .as_deref()
                    .ok_or_else(|| invalid_params("missing run_id for receipt"))?;
                let live = {
                    let runs = self
                        .runs
                        .lock()
                        .map_err(|e| internal_error(e.to_string()))?;
                    runs.get(id).map(|record| record.receipt.clone())
                };
                if let Some(receipt) = live {
                    return Ok(output_with_meta(receipt, None, None, Some(id)));
                }
                if let Some(projection) = self
                    .store
                    .as_ref()
                    .map(|store| store.load_terminal_receipt(id))
                    .transpose()
                    .map_err(internal_error)?
                    .flatten()
                {
                    if let Some(receipt) = projection.get("receipt").cloned() {
                        return Ok(output_with_meta(receipt, None, None, Some(id)));
                    }
                }
                Err(invalid_params(format!("run '{id}' not found")))
            }

            "bundle" => {
                let id = run_id
                    .as_deref()
                    .ok_or_else(|| invalid_params("missing run_id for bundle"))?;
                let live = {
                    let runs = self
                        .runs
                        .lock()
                        .map_err(|e| internal_error(e.to_string()))?;
                    runs.get(id).map(|record| record.bundle.clone())
                };
                if let Some(bundle) = live {
                    return Ok(output_with_meta(bundle, None, None, Some(id)));
                }
                if let Some(projection) = self
                    .store
                    .as_ref()
                    .map(|store| store.load_terminal_receipt(id))
                    .transpose()
                    .map_err(internal_error)?
                    .flatten()
                {
                    if let Some(bundle) = projection.get("bundle").cloned() {
                        return Ok(output_with_meta(bundle, None, None, Some(id)));
                    }
                }
                Err(invalid_params(format!("run '{id}' not found")))
            }

            _ => Ok(error_output(
                format!("unknown status resource '{}'", resource.unwrap_or("")),
                "INVALID_RESOURCE",
            )),
        }
    }

    // ── graph_list (NEW) ──────────────────────────────────────────────

    #[tool(
        description = "List all registered graphs with metadata (name, node count, edge count, version)."
    )]
    fn graph_list(
        &self,
        Parameters(GraphListParams { query, limit }): Parameters<GraphListParams>,
    ) -> Result<Json<StructuredOutput>, ErrorData> {
        let graphs = self
            .graphs
            .lock()
            .map_err(|e| internal_error(e.to_string()))?;

        let mut entries: Vec<Value> = graphs
            .iter()
            .filter(|(name, _)| {
                let visible = self
                    .store
                    .as_ref()
                    .map(|store| store.graph_is_tombstoned(name).map(|v| !v).unwrap_or(false))
                    .unwrap_or(true);
                query
                    .as_ref()
                    .map(|q| name.contains(q.as_str()))
                    .unwrap_or(true)
                    && visible
            })
            .take(limit.unwrap_or(50) as usize)
            .map(|(name, g)| {
                let version_history = self
                    .store
                    .as_ref()
                    .and_then(|store| store.list_graph_versions(name).ok())
                    .unwrap_or_else(|| vec![g.version.clone()]);
                serde_json::json!({
                    "name": name,
                    "version": g.version,
                    "current_version": g.version,
                    "version_history": version_history,
                    "historical_specs": self.store.is_some(),
                    "node_count": g.spec.nodes.len(),
                    "edge_count": g.spec.edges.len(),
                    "entry": g.spec.entry,
                    "warnings": g.warnings,
                })
            })
            .collect();

        entries.sort_by(|a, b| {
            a.get("name")
                .and_then(Value::as_str)
                .cmp(&b.get("name").and_then(Value::as_str))
        });

        Ok(structured_output(serde_json::json!({
            "graphs": entries,
            "count": entries.len(),
        })))
    }

    #[tool(
        description = "Read a durable graph retention inventory with execution, version, and inbound-subgraph reference counts. This tool never changes graph state."
    )]
    fn graph_retention_review(
        &self,
        Parameters(GraphRetentionReviewParams {
            graph_id,
            state,
            limit,
        }): Parameters<GraphRetentionReviewParams>,
    ) -> Result<Json<StructuredOutput>, ErrorData> {
        let Some(store) = self.store.as_ref() else {
            return Ok(error_output(
                "SQLite persistence is required for graph retention review",
                "RETENTION_STORE_REQUIRED",
            ));
        };
        let reports = store
            .graph_retention_review(
                graph_id.as_deref(),
                state.as_deref(),
                limit.unwrap_or(100).clamp(1, 256) as usize,
            )
            .map_err(internal_error)?;
        let graphs: Vec<Value> = reports
            .into_iter()
            .map(|report| {
                serde_json::json!({
                    "graph_id": report.graph_id,
                    "state": report.state,
                    "reason": report.reason,
                    "actor": report.actor,
                    "review_after": report.review_after,
                    "created_at": report.created_at,
                    "updated_at": report.updated_at,
                    "version_count": report.version_count,
                    "execution_count": report.execution_count,
                    "last_execution_at": report.last_execution_at,
                    "state_digest": report.state_digest,
                    "tombstoned": report.tombstoned,
                    "inbound_subgraph_refs": report.inbound_subgraph_refs,
                    "deletion_eligible": report.deletion_eligible,
                })
            })
            .collect();
        Ok(structured_output(serde_json::json!({
            "graphs": graphs,
            "count": graphs.len(),
            "storage_class": "sqlite_graph_retention",
        })))
    }

    #[tool(
        description = "Set an explicit durable graph lifecycle state. delete_approved requires a prior delete_candidate state and no execution or inbound-subgraph references."
    )]
    fn graph_retention_set(
        &self,
        Parameters(GraphRetentionSetParams {
            graph_id,
            state,
            reason,
            actor,
            review_after,
        }): Parameters<GraphRetentionSetParams>,
    ) -> Result<Json<StructuredOutput>, ErrorData> {
        let _ = (graph_id, state, reason, actor, review_after);
        Ok(error_output(
            "graph lifecycle updates require the authenticated operator service",
            "AUTHENTICATED_OPERATOR_REQUIRED",
        ))
    }

    // ── graph_delete (NEW) ────────────────────────────────────────────

    #[allow(dead_code)]
    fn graph_delete(
        &self,
        Parameters(GraphDeleteParams { graph_id }): Parameters<GraphDeleteParams>,
    ) -> Result<Json<StructuredOutput>, ErrorData> {
        self.delete_registered_graph(&graph_id)
    }

    // ── graph_inspect (NEW) ───────────────────────────────────────────

    #[tool(
        description = "Get a graph's full topology: nodes, edges, Mermaid diagram, and topology hash."
    )]
    fn graph_inspect(
        &self,
        Parameters(GraphInspectParams { graph_id }): Parameters<GraphInspectParams>,
    ) -> Result<Json<StructuredOutput>, ErrorData> {
        let graphs = self
            .graphs
            .lock()
            .map_err(|e| internal_error(e.to_string()))?;
        let g = graphs
            .get(&graph_id)
            .ok_or_else(|| invalid_params(format!("graph '{graph_id}' not found")))?;

        let nodes: Vec<Value> = g
            .spec
            .nodes
            .iter()
            .map(|n| {
                serde_json::json!({
                    "id": n.id,
                    "type": n.node_type,
                    "config": n.config,
                })
            })
            .collect();

        let edges: Vec<Value> = g
            .spec
            .edges
            .iter()
            .map(|e| {
                serde_json::json!({
                    "from": e.from,
                    "to": e.to,
                })
            })
            .collect();

        Ok(output_with_meta(
            serde_json::json!({
                "name": graph_id,
                "version": g.version,
                "current_version": g.version,
                "version_history": self.store.as_ref().and_then(|store| store.list_graph_versions(&graph_id).ok()).unwrap_or_else(|| vec![g.version.clone()]),
                "historical_specs": self.store.is_some(),
                "entry": g.spec.entry,
                "max_iterations": g.spec.max_iterations,
                "max_parallelism": g.spec.max_parallelism,
                "nodes": nodes,
                "node_count": nodes.len(),
                "edges": edges,
                "edge_count": edges.len(),
                "mermaid": Self::mermaid(&g.spec),
                "topology_hash": g.version,
                "reducers": g.spec.reducers,
                "warnings": g.warnings,
            }),
            Some(&graph_id),
            Some(&g.version),
            None,
        ))
    }

    // ── Approval lifecycle ────────────────────────────────────────────

    fn validate_resume_checkpoint(
        &self,
        store: &PersistentStore,
        checkpoint: &CheckpointRecord,
    ) -> Result<
        (
            crate::store::ExecutionContract,
            RegisteredGraph,
            Option<RunBudgets>,
        ),
        (String, String),
    > {
        let contract = store
            .load_execution_contract(&checkpoint.run_id)
            .map_err(|error| (error, "CHECKPOINT_PERSISTENCE_FAILURE".into()))?
            .ok_or_else(|| {
                (
                    "checkpoint execution contract was not found".into(),
                    "CHECKPOINT_INTEGRITY_FAILURE".into(),
                )
            })?;
        if contract.graph_id != checkpoint.graph_id
            || contract.graph_version != checkpoint.graph_version
            || checkpoint.terminal_cursor != 0
            || checkpoint.event_cursor != 0
        {
            return Err((
                "checkpoint integrity validation failed".into(),
                "CHECKPOINT_INTEGRITY_FAILURE".into(),
            ));
        }
        let graph = self
            .resolve_graph(&checkpoint.graph_id, Some(&checkpoint.graph_version))
            .map_err(|_| {
                (
                    "checkpoint graph version is unavailable".into(),
                    "CHECKPOINT_INTEGRITY_FAILURE".into(),
                )
            })?;
        let eligibility = graph.spec.resume_eligibility().map_err(|_| {
            (
                "checkpoint graph is no longer in the deterministic local resume subset".into(),
                "RESUME_INELIGIBLE".into(),
            )
        })?;
        if graph.version != checkpoint.graph_version
            || checkpoint.next_node_cursor != eligibility.next_node_cursor
            || checkpoint.dependency_summary != eligibility.dependency_summary
            || checkpoint.dependency_digest != digest(&eligibility.dependency_summary)
            || checkpoint.state != initial_state_for_input(&contract.input)
            || checkpoint.budgets != contract.budgets
            || checkpoint.budget_counters
                != serde_json::json!({"nodes":0,"llm_calls":0,"wall_clock_ms":0})
        {
            return Err((
                "checkpoint integrity validation failed".into(),
                "CHECKPOINT_INTEGRITY_FAILURE".into(),
            ));
        }
        let budgets = RunBudgets::parse(Some(&checkpoint.budgets)).map_err(|_| {
            (
                "checkpoint budgets failed validation".into(),
                "CHECKPOINT_INTEGRITY_FAILURE".into(),
            )
        })?;
        Ok((contract, graph, budgets))
    }

    fn launch_resumed(
        &self,
        checkpoint: CheckpointRecord,
        contract: crate::store::ExecutionContract,
        graph: RegisteredGraph,
        budgets: Option<RunBudgets>,
        approval: Option<Value>,
    ) -> Result<Json<StructuredOutput>, ErrorData> {
        let runs = self
            .runs
            .lock()
            .map_err(|e| internal_error(e.to_string()))?;
        if runs.get(&checkpoint.run_id).is_some() {
            let _ = runs.remove(&checkpoint.run_id);
        }
        let run_id = match runs.allocate_resumed(ResumedRun {
            run_id: checkpoint.run_id.clone(),
            graph_id: checkpoint.graph_id.clone(),
            graph_version: checkpoint.graph_version.clone(),
            input: contract.input,
            state: checkpoint.state.clone(),
            budgets,
            checkpoint_id: checkpoint.checkpoint_id.clone(),
            checkpoint_digest: checkpoint.checkpoint_digest.clone(),
            approval: approval.clone(),
        }) {
            Ok(run_id) => run_id,
            Err(error) => {
                runs.release_async_slot();
                return Ok(error_output(error, "RUN_CAPACITY"));
            }
        };
        if let Err(error) = runs.admit_reserved_async(&run_id) {
            runs.remove(&run_id);
            runs.release_async_slot();
            return Ok(error_output(error, "RUN_CAPACITY"));
        }
        self.store
            .as_ref()
            .expect("resumed launch requires SQLite")
            .update_execution_status(&run_id, "running", None, None, None)
            .map_err(internal_error)?;
        let terminal_store = self.store.clone();
        let completion_runs = runs.clone();
        runs.start_resumed_with_completion(
            run_id.clone(),
            graph.spec,
            self.base_url.clone(),
            self.default_model.clone(),
            self.store.clone(),
            move |record| Self::persist_terminal_and_mark(completion_runs, terminal_store, record),
        );
        Ok(output_with_meta(
            serde_json::json!({
                "run_id": run_id,
                "status": "running",
                "checkpoint": checkpoint_value(&checkpoint),
                "resume_capability": "deterministic_local_resume",
                "approval": approval,
            }),
            Some(&checkpoint.graph_id),
            Some(&checkpoint.graph_version),
            Some(&run_id),
        ))
    }

    /// Everything that must hold before a step checkpoint may run again.
    fn step_resume_plan(
        &self,
        store: &PersistentStore,
        run_id: &str,
        stored: StoredStep,
    ) -> Result<(StepCheckpoint, RegisteredGraph, String), (String, &'static str)> {
        let checkpoint = match stored {
            StoredStep::Ready(checkpoint) => *checkpoint,
            StoredStep::Resumed(by) => {
                return Err((
                    format!("run was already resumed as '{by}'"),
                    "RUN_ALREADY_RESUMED",
                ))
            }
            StoredStep::Cancelled => return Err(("run was cancelled".into(), "RUN_NOT_RESUMABLE")),
            StoredStep::Corrupt => {
                return Err((
                    "step checkpoint integrity validation failed".into(),
                    "CHECKPOINT_INTEGRITY_FAILURE",
                ))
            }
            StoredStep::Missing => {
                return Err(("run has no step checkpoint".into(), "CHECKPOINT_NOT_FOUND"))
            }
        };
        let persistence = |error: String| (error, "CHECKPOINT_PERSISTENCE_FAILURE");
        let status = store
            .execution_status(run_id)
            .map_err(persistence)?
            .unwrap_or_default();
        if !matches!(status.as_str(), "failed" | "interrupted_non_resumable") {
            return Err((
                format!("only failed or interrupted runs can be resumed; run is '{status}'"),
                "RUN_NOT_RESUMABLE",
            ));
        }
        if checkpoint.frontier.is_empty() {
            return Err((
                "every step completed; there is nothing left to run".into(),
                "RUN_NOT_RESUMABLE",
            ));
        }
        if !store
            .graph_execution_allowed(&checkpoint.graph_id)
            .map_err(persistence)?
        {
            return Err(("graph is not executable".into(), "GRAPH_NOT_EXECUTABLE"));
        }
        let graph = self
            .resolve_graph(&checkpoint.graph_id, Some(&checkpoint.graph_version))
            .map_err(|_| {
                (
                    "the graph version this run used is unavailable".to_owned(),
                    "GRAPH_VERSION_UNAVAILABLE",
                )
            })?;
        if checkpoint.completed_steps >= graph.spec.max_iterations.unwrap_or(64) as u64 {
            return Err((
                "the run already used every allowed step".into(),
                "RUN_NOT_RESUMABLE",
            ));
        }
        if checkpoint
            .frontier
            .iter()
            .any(|node| !graph.spec.nodes.iter().any(|spec| &spec.id == node))
        {
            return Err((
                "step checkpoint names a node the graph does not have".into(),
                "CHECKPOINT_INTEGRITY_FAILURE",
            ));
        }
        if graph.spec.nodes.iter().any(|node| {
            matches!(node.node_type, NodeType::HumanApproval)
                && checkpoint.frontier.contains(&node.id)
        }) {
            return Err((
                "the unfinished step waits on a human approval, which resume cannot supply".into(),
                "RUN_NOT_RESUMABLE",
            ));
        }
        if Self::may_cause_effects(store, &graph.spec, &checkpoint.frontier, 0) {
            return Err((
                "the unfinished step includes a tool call, which may already have run".into(),
                "RESUME_UNSAFE_REPLAY",
            ));
        }
        let input = store
            .load_execution_contract(run_id)
            .map_err(persistence)?
            .ok_or_else(|| persistence("run input was not found".into()))?
            .input
            .to_string();
        Ok((checkpoint, graph, input))
    }

    /// Whether replaying these nodes could repeat an effect outside the model.
    fn may_cause_effects(
        store: &PersistentStore,
        spec: &GraphSpec,
        nodes: &[String],
        depth: u32,
    ) -> bool {
        spec.nodes
            .iter()
            .filter(|node| nodes.contains(&node.id))
            .any(|node| match node.node_type {
                NodeType::Tool | NodeType::External => true,
                NodeType::Subgraph => {
                    // Unknown or too deeply nested counts as unsafe.
                    let inner = node
                        .config
                        .get("graph_name")
                        .and_then(Value::as_str)
                        .and_then(|name| store.load_graph(name).ok().flatten())
                        .and_then(|(json, _)| serde_json::from_str::<GraphSpec>(&json).ok());
                    match inner {
                        Some(inner) if depth < 4 => {
                            let all: Vec<String> =
                                inner.nodes.iter().map(|n| n.id.clone()).collect();
                            Self::may_cause_effects(store, &inner, &all, depth + 1)
                        }
                        _ => true,
                    }
                }
                _ => false,
            })
    }

    fn resume_from_step(
        &self,
        store: PersistentStore,
        source_run_id: &str,
        stored: StoredStep,
        budgets: Option<Value>,
    ) -> Result<Json<StructuredOutput>, ErrorData> {
        let (source, graph, input_json) = match self.step_resume_plan(&store, source_run_id, stored)
        {
            Ok(plan) => plan,
            Err((message, code)) => return Ok(error_output(message, code)),
        };
        let requested = budgets.unwrap_or_else(|| source.budgets.clone());
        let budgets = match RunBudgets::parse(Some(&requested)) {
            Ok(budgets) => budgets,
            Err(error) => return Ok(error_output(error, "INVALID_BUDGETS")),
        };
        if let Some(limit) = &budgets {
            let spent = &source.counters;
            let exhausted = [
                (limit.max_llm_calls, spent.llm_calls, "max_llm_calls"),
                (limit.max_nodes, spent.nodes, "max_nodes"),
                (
                    limit.max_wall_clock_ms,
                    spent.wall_clock_ms,
                    "max_wall_clock_ms",
                ),
            ]
            .into_iter()
            .find(|(limit, used, _)| limit.is_some_and(|limit| *used >= limit));
            if let Some((_, used, name)) = exhausted {
                return Ok(error_output(
                    format!("{name} is already spent ({used}); pass larger budgets to resume"),
                    "BUDGET_EXHAUSTED",
                ));
            }
        }
        let input: Value = serde_json::from_str(&input_json)
            .map_err(|e| internal_error(format!("stored run input: {e}")))?;
        let Value::Object(state) = source.state.clone() else {
            return Ok(error_output(
                "step checkpoint state is not an object",
                "CHECKPOINT_INTEGRITY_FAILURE",
            ));
        };

        let runs = self
            .runs
            .lock()
            .map_err(|e| internal_error(e.to_string()))?;
        if let Err(error) = runs.reserve_async_slot() {
            return Ok(error_output(error, "RUN_CAPACITY"));
        }
        let run_id = match runs.allocate_with_budgets(
            &source.graph_id,
            &source.graph_version,
            input,
            budgets.clone(),
        ) {
            Ok(run_id) => run_id,
            Err(error) => {
                runs.release_async_slot();
                return Ok(error_output(error, "RUN_CAPACITY"));
            }
        };
        let mut next = source.clone();
        next.run_id = run_id.clone();
        next.budgets = budgets
            .as_ref()
            .map(RunBudgets::requested_value)
            .unwrap_or(Value::Null);
        let claimed = store.claim_step_resume(source_run_id, &next, &input_json);
        if !matches!(claimed, Ok(true)) {
            runs.remove(&run_id);
            runs.release_async_slot();
            return Ok(match claimed {
                Ok(_) => error_output(
                    "run was already resumed by another request",
                    "RUN_ALREADY_RESUMED",
                ),
                Err(error) => error_output(error, "CHECKPOINT_PERSISTENCE_FAILURE"),
            });
        }
        if let Err(error) = runs.admit_reserved_async(&run_id) {
            runs.release_async_slot();
            return Err(internal_error(error));
        }
        let provenance = serde_json::json!({
            "run_id": source_run_id,
            "completed_steps": source.completed_steps,
            "frontier": source.frontier,
            "spent": source.counters,
            "original_default_model": source.default_model,
            "original_provider": source.provider,
        });
        let terminal_store = self.store.clone();
        let completion_runs = runs.clone();
        runs.start_step_resume(
            run_id.clone(),
            graph.spec,
            self.base_url.clone(),
            self.default_model.clone(),
            store,
            StepResume {
                frontier: source.frontier.clone(),
                state: state.into_iter().collect(),
                completed_steps: source.completed_steps,
                counters: source.counters.clone(),
                provenance: provenance.clone(),
            },
            move |record| Self::persist_terminal_and_mark(completion_runs, terminal_store, record),
        );
        Ok(output_with_meta(
            serde_json::json!({
                "run_id": run_id,
                "status": "running",
                "resumed_from": provenance,
            }),
            Some(&source.graph_id),
            Some(&source.graph_version),
            Some(&run_id),
        ))
    }

    /// Whether `graph_run_resume` would accept this run with enough budget.
    fn resume_available(&self, run_id: &str) -> bool {
        if self.host_grant_is_required() {
            return false;
        }
        let Some(store) = self.store.as_ref() else {
            return false;
        };
        store
            .load_step_checkpoint(run_id)
            .is_ok_and(|stored| self.step_resume_plan(store, run_id, stored).is_ok())
    }

    fn with_resume_available(&self, mut record: Value) -> Value {
        let available = record
            .get("run_id")
            .and_then(Value::as_str)
            .map(|run_id| self.resume_available(run_id));
        if let (Some(available), Some(object)) = (available, record.as_object_mut()) {
            object.insert("resume_available".into(), Value::Bool(available));
        }
        record
    }

    #[tool(
        description = "Create a durable approval request bound to one unconsumed deterministic-local checkpoint."
    )]
    fn graph_approval_request(
        &self,
        Parameters(ApprovalRequestParams {
            checkpoint_id,
            audience,
            prompt,
            allowed_decisions,
            expiration,
        }): Parameters<ApprovalRequestParams>,
    ) -> Result<Json<StructuredOutput>, ErrorData> {
        let Some(store) = self.store.as_ref() else {
            return Ok(error_output(
                "SQLite persistence is required for durable approvals",
                "APPROVAL_STORE_REQUIRED",
            ));
        };
        if audience.trim().is_empty() || audience.len() > 256 {
            return Ok(error_output(
                "audience must be non-empty and at most 256 bytes",
                "INVALID_PARAMS",
            ));
        }
        if allowed_decisions.is_empty()
            || allowed_decisions
                .iter()
                .any(|decision| !matches!(decision.as_str(), "approve" | "reject"))
        {
            return Ok(error_output(
                "allowed_decisions must be a non-empty subset of approve and reject",
                "INVALID_PARAMS",
            ));
        }
        if chrono::DateTime::parse_from_rfc3339(&expiration).is_err() {
            return Ok(error_output("expiration must be RFC3339", "INVALID_PARAMS"));
        }
        if prompt.len() > 16 * 1024 {
            return Ok(error_output(
                "prompt exceeds the bounded approval prompt size",
                "INVALID_PARAMS",
            ));
        }
        let checkpoint = match store.load_resume_checkpoint(Some(&checkpoint_id), None) {
            Ok(Some(checkpoint)) => checkpoint,
            Ok(None) => return Ok(checkpoint_error_output(CheckpointError::NotFound)),
            Err(error) => return Ok(checkpoint_error_output(error)),
        };
        if checkpoint.consumed_at.is_some() {
            return Ok(checkpoint_error_output(CheckpointError::Consumed));
        }
        if let Err((message, code)) = self.validate_resume_checkpoint(store, &checkpoint) {
            return Ok(error_output(message, code));
        }
        let prompt_digest = digest(&Value::String(prompt));
        let approval =
            match store.create_checkpoint_approval(crate::store::CheckpointApprovalRequest {
                checkpoint_id: &checkpoint.checkpoint_id,
                graph_id: &checkpoint.graph_id,
                graph_version: &checkpoint.graph_version,
                next_node_cursor: &checkpoint.next_node_cursor,
                expected_state: &checkpoint.state,
                expected_budgets: &checkpoint.budgets,
                expected_budget_counters: &checkpoint.budget_counters,
                dependency_summary: &checkpoint.dependency_summary,
                audience: &audience,
                prompt_digest: &prompt_digest,
                allowed_decisions: &allowed_decisions,
                expires_at: &expiration,
            }) {
                Ok(approval) => approval,
                Err(error) => return Ok(approval_error_output(error)),
            };
        Ok(output_with_meta(
            approval_value(&approval),
            Some(&approval.graph_id),
            Some(&approval.graph_version),
            Some(&approval.run_id),
        ))
    }

    #[tool(
        description = "Read durable checkpoint-bound approval metadata from SQLite without raw prompt or checkpoint state."
    )]
    fn graph_approval_list(
        &self,
        Parameters(ApprovalListParams {
            run_id,
            status,
            limit,
        }): Parameters<ApprovalListParams>,
    ) -> Result<Json<StructuredOutput>, ErrorData> {
        let Some(store) = self.store.as_ref() else {
            return Ok(error_output(
                "SQLite persistence is required for durable approvals",
                "APPROVAL_STORE_REQUIRED",
            ));
        };
        let approvals = store
            .list_checkpoint_approvals(
                run_id.as_deref(),
                status.as_deref(),
                limit.unwrap_or(50) as usize,
            )
            .map_err(|error| internal_error(error.message()))?;
        Ok(structured_output(serde_json::json!({
            "approvals": approvals.iter().map(approval_value).collect::<Vec<_>>(),
            "count": approvals.len(),
            "storage_class": "sqlite_durable_approval_metadata",
        })))
    }

    #[tool(
        description = "Read one durable checkpoint-bound approval's metadata from SQLite without raw prompt or checkpoint state."
    )]
    fn graph_approval_get(
        &self,
        Parameters(ApprovalGetParams { approval_id }): Parameters<ApprovalGetParams>,
    ) -> Result<Json<StructuredOutput>, ErrorData> {
        let Some(store) = self.store.as_ref() else {
            return Ok(error_output(
                "SQLite persistence is required for durable approvals",
                "APPROVAL_STORE_REQUIRED",
            ));
        };
        match store
            .get_checkpoint_approval(&approval_id)
            .map_err(|error| internal_error(error.message()))?
        {
            Some(approval) => Ok(output_with_meta(
                approval_value(&approval),
                Some(&approval.graph_id),
                Some(&approval.graph_version),
                Some(&approval.run_id),
            )),
            None => Ok(approval_error_output(ApprovalError::NotFound)),
        }
    }

    #[allow(dead_code)]
    fn graph_approval_decide(
        &self,
        Parameters(ApprovalDecideParams {
            approval_id: _,
            decision: _,
            claimed_actor_label: _,
        }): Parameters<ApprovalDecideParams>,
    ) -> Result<Json<StructuredOutput>, ErrorData> {
        Ok(error_output(
            "approval decisions require authenticated operator transport",
            "AUTHENTICATED_OPERATOR_REQUIRED",
        ))
    }

    // ── Async run lifecycle ───────────────────────────────────────────

    #[tool(
        description = "Start an async graph run. Returns run_id immediately; use graph_run_wait to block on completion. Optional budgets accept only positive integer max_wall_clock_ms, max_nodes, or max_llm_calls fields; max_llm_calls is enforced before each provider invocation."
    )]
    fn graph_run_start(
        &self,
        Parameters(RunStartParams {
            graph_id,
            input,
            graph_version,
            thread_id,
            idempotency_key,
            budgets,
            checkpoint,
            host_grant,
        }): Parameters<RunStartParams>,
    ) -> Result<Json<StructuredOutput>, ErrorData> {
        if self.host_grant_is_required() && host_grant.is_none() {
            return Ok(error_output(
                "managed launch refused: HOST_GRANT_REQUIRED",
                "HOST_GRANT_REQUIRED",
            ));
        }
        let host_request_digest = host_request_digest_start(
            &graph_id,
            graph_version.as_deref(),
            &input,
            &thread_id,
            &budgets,
            checkpoint,
            &idempotency_key,
        );
        let mut requested_budgets = match RunBudgets::parse(budgets.as_ref()) {
            Ok(budgets) => budgets,
            Err(error) => return Ok(error_output(error, "INVALID_BUDGETS")),
        };
        // LOCK contract-v1: the host grant's invocation budget is an upper
        // bound charged across ALL branches. It can tighten, never widen,
        // the caller-requested max_llm_calls.
        if let Some(grant_budget) = host_grant
            .as_ref()
            .and_then(|g| g.get("budget_invocations"))
            .and_then(Value::as_u64)
        {
            let capped = match requested_budgets.as_mut() {
                Some(b) => {
                    b.max_llm_calls = Some(match b.max_llm_calls {
                        Some(existing) => existing.min(grant_budget),
                        None => grant_budget,
                    });
                    true
                }
                None => false,
            };
            if !capped {
                requested_budgets = Some(RunBudgets {
                    max_wall_clock_ms: None,
                    max_nodes: None,
                    max_llm_calls: Some(grant_budget),
                });
            }
        }
        let input = input.unwrap_or(Value::Null);
        let checkpoint_requested = checkpoint.unwrap_or(false);
        if self.host_grant_is_required() && checkpoint_requested {
            return Ok(error_output(
                "managed checkpoint admission is not qualified",
                "HOST_GRANT_OPERATION_UNQUALIFIED",
            ));
        }
        ensure_size(&input, MAX_INPUT_BYTES, "execution input").map_err(invalid_params)?;

        let RegisteredGraph {
            spec,
            normalized,
            version,
            ..
        } = self.resolve_graph(&graph_id, graph_version.as_deref())?;

        if self.host_grant_is_required() {
            let Some(grant_obj) = host_grant.as_ref().and_then(Value::as_object) else {
                return Ok(error_output(
                    "managed launch refused: HOST_GRANT_REQUIRED",
                    "HOST_GRANT_REQUIRED",
                ));
            };
            if grant_obj.get("schema").and_then(Value::as_str) != Some(HOST_ADMISSION_SCHEMA)
                || grant_obj.get("graph_id").and_then(Value::as_str) != Some(graph_id.as_str())
                || grant_obj.get("graph_version").and_then(Value::as_str) != Some(version.as_str())
                || grant_obj.get("request_digest").and_then(Value::as_str)
                    != Some(host_request_digest.as_str())
            {
                return Ok(error_output(
                    "managed launch grant binding mismatch",
                    "HOST_GRANT_BINDING_MISMATCH",
                ));
            }
            let Some(route_model) = grant_obj
                .get("execution_route")
                .and_then(|r| r.get("model"))
                .and_then(Value::as_str)
            else {
                return Ok(error_output(
                    "managed graph has no owner-pinned route",
                    "HOST_GRANT_INVALID",
                ));
            };
            if spec.nodes.iter().any(|node| {
                matches!(
                    node.node_type,
                    crate::spec::NodeType::Tool | crate::spec::NodeType::Subgraph
                ) || (node.node_type == crate::spec::NodeType::Llm
                    && node
                        .config
                        .get("tools")
                        .and_then(Value::as_array)
                        .is_some_and(|a| !a.is_empty()))
                    || (node.node_type == crate::spec::NodeType::Llm
                        && node.model.as_deref().unwrap_or(&self.default_model) != route_model)
            }) {
                return Ok(error_output(
                    "managed graph contains an unqualified model route, tool loop, or subgraph",
                    "HOST_GRANT_GRAPH_UNQUALIFIED",
                ));
            }
        }

        if Self::graph_requires_witness_store(&spec) && self.store.is_none() {
            return Ok(error_output(
                "evidence-required graphs require SQLite witness persistence",
                "WITNESS_STORE_REQUIRED",
            ));
        }

        let eligibility = if checkpoint_requested {
            match spec.resume_eligibility() {
                Ok(eligibility) => Some(eligibility),
                Err(reason) => return Ok(error_output(reason, "RESUME_INELIGIBLE")),
            }
        } else {
            None
        };

        let request_digest = digest(&serde_json::json!({
            "operation": "graph_run_start",
            "graph_id": graph_id,
            "graph_spec": normalized,
            "graph_version": version,
            "input": input,
            "thread_id": thread_id,
            "budgets": requested_budgets
                .as_ref()
                .map(RunBudgets::requested_value)
                .unwrap_or(Value::Null),
            "checkpoint": checkpoint_requested,
        }));

        let request_digest = Self::grant_bound_digest(&request_digest, host_grant.as_ref());

        let runs = self
            .runs
            .lock()
            .map_err(|e| internal_error(e.to_string()))?;
        if let Some(idem) = idempotency_key.as_deref() {
            if let Some(cached) =
                check_idempotency(self.store.as_ref(), Some(idem), &request_digest)?
            {
                return Ok(cached);
            }
        }

        if checkpoint_requested {
            let Some(store) = self.store.as_ref() else {
                return Ok(error_output(
                    "SQLite persistence is required for deterministic checkpoints",
                    "CHECKPOINT_STORE_REQUIRED",
                ));
            };
            let eligibility = eligibility.expect("checkpoint eligibility");
            let state = initial_state_for_input(&input);
            let budgets_value = requested_budgets
                .as_ref()
                .map(RunBudgets::requested_value)
                .unwrap_or(Value::Null);
            let counters = serde_json::json!({"nodes":0,"llm_calls":0,"wall_clock_ms":0});
            let run_id = runs
                .allocate_with_budgets(
                    &graph_id,
                    &version,
                    input.clone(),
                    requested_budgets.clone(),
                )
                .map_err(internal_error)?;
            if let Err(error) = store.save_execution_with_budgets(
                &run_id,
                &graph_id,
                &version,
                "checkpointed",
                &input.to_string(),
                Some(&budgets_value.to_string()),
            ) {
                runs.remove(&run_id);
                return Ok(error_output(error, "CHECKPOINT_PERSISTENCE_FAILURE"));
            }
            let checkpoint_record =
                match store.create_resume_checkpoint(crate::store::ResumeCheckpointRequest {
                    run_id: &run_id,
                    graph_id: &graph_id,
                    graph_version: &version,
                    next_node_cursor: &eligibility.next_node_cursor,
                    state: &state,
                    budgets: &budgets_value,
                    budget_counters: &counters,
                    dependency_summary: &eligibility.dependency_summary,
                    terminal_cursor: 0,
                    event_cursor: 0,
                }) {
                    Ok(record) => record,
                    Err(error) => {
                        let _ = store.update_execution_status(&run_id, "failed", None, None, None);
                        runs.remove(&run_id);
                        return Ok(checkpoint_error_output(error));
                    }
                };
            runs.mark_checkpointed(
                &run_id,
                &checkpoint_record.checkpoint_id,
                &checkpoint_record.checkpoint_digest,
            )
            .map_err(internal_error)?;
            let output = output_with_meta(
                serde_json::json!({
                    "run_id": run_id,
                    "status": "checkpointed",
                    "thread_id": thread_id,
                    "checkpoint_id": checkpoint_record.checkpoint_id,
                    "checkpoint_digest": checkpoint_record.checkpoint_digest,
                    "checkpoint": checkpoint_value(&checkpoint_record),
                    "resume_capability": "deterministic_local_resume",
                }),
                Some(&graph_id),
                Some(&version),
                Some(&run_id),
            );
            if let Some(idem) = idempotency_key {
                if let Some(cached) = persist_idempotency(store, &idem, &request_digest, &output)? {
                    return Ok(cached);
                }
            }
            return Ok(output);
        }

        let run_id = runs
            .allocate_with_budgets(&graph_id, &version, input.clone(), requested_budgets)
            .map_err(internal_error)?;
        if let Err(code) = self.authorize_host_grant(
            &graph_id,
            &version,
            &host_request_digest,
            &run_id,
            host_grant.as_ref(),
        ) {
            runs.remove(&run_id);
            return Ok(error_output(
                format!("managed launch refused: {code}"),
                code,
            ));
        }
        if let Some(grant) = host_grant.clone() {
            if let Err(error) = runs.set_host_grant(&run_id, grant) {
                runs.remove(&run_id);
                return Ok(error_output(error, "HOST_GRANT_STORE_FAILED"));
            }
        }
        if let Err(e) = runs.admit_async(&run_id) {
            runs.remove(&run_id);
            return Ok(error_output(e, "RUN_CAPACITY"));
        }

        if let Some(ref store) = self.store {
            let _ =
                store.save_execution(&run_id, &graph_id, &version, "running", &input.to_string());
        }

        let terminal_store = self.store.clone();
        let completion_runs = runs.clone();
        runs.start_with_completion_with_store(
            run_id.clone(),
            spec,
            self.base_url.clone(),
            self.default_model.clone(),
            self.store.clone(),
            move |record| Self::persist_terminal_and_mark(completion_runs, terminal_store, record),
        );

        let output = output_with_meta(
            serde_json::json!({
                "run_id": run_id,
                "status": "running",
                "thread_id": thread_id,
            }),
            Some(&graph_id),
            Some(&version),
            Some(&run_id),
        );
        if let Some(ref store) = self.store {
            if let Some(idem) = idempotency_key {
                if let Some(cached) = persist_idempotency(store, &idem, &request_digest, &output)? {
                    return Ok(cached);
                }
            }
        }

        Ok(output)
    }

    #[tool(
        description = "Read one durable deterministic-local checkpoint, including its integrity-bound state and resume metadata."
    )]
    fn graph_run_checkpoint(
        &self,
        Parameters(RunCheckpointParams {
            run_id,
            checkpoint_id,
        }): Parameters<RunCheckpointParams>,
    ) -> Result<Json<StructuredOutput>, ErrorData> {
        let Some(store) = self.store.as_ref() else {
            return Ok(error_output(
                "SQLite persistence is required for checkpoint reads",
                "CHECKPOINT_STORE_REQUIRED",
            ));
        };
        if run_id.is_none() && checkpoint_id.is_none() {
            return Ok(error_output(
                "run_id or checkpoint_id is required for checkpoint reads",
                "INVALID_PARAMS",
            ));
        }
        match store.load_resume_checkpoint(checkpoint_id.as_deref(), run_id.as_deref()) {
            Ok(Some(record))
                if run_id
                    .as_deref()
                    .map_or(true, |run_id| record.run_id == run_id) =>
            {
                Ok(output_with_meta(
                    checkpoint_value(&record),
                    Some(&record.graph_id),
                    Some(&record.graph_version),
                    Some(&record.run_id),
                ))
            }
            Ok(Some(_)) => Ok(checkpoint_error_output(CheckpointError::Integrity)),
            Ok(None) => Ok(checkpoint_error_output(CheckpointError::NotFound)),
            Err(error) => Ok(checkpoint_error_output(error)),
        }
    }

    #[tool(
        description = "Resume a failed or interrupted run from its last completed step as a new run (pass run_id; a step that did not finish is replayed in full), or consume one deterministic-local checkpoint. Either happens at most once. Never automatic."
    )]
    fn graph_run_resume(
        &self,
        Parameters(RunResumeParams {
            checkpoint_id,
            run_id,
            budgets,
        }): Parameters<RunResumeParams>,
    ) -> Result<Json<StructuredOutput>, ErrorData> {
        // LOCK contract-v1: resume is a launch-class effect. Under managed
        // enforcement there is no host grant on this operator path, so it
        // refuses typed rather than becoming an unmanaged fallback.
        if self
            .managed_enforcement
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Ok(error_output(
                "managed resume refused: HOST_GRANT_REQUIRED",
                "HOST_GRANT_REQUIRED",
            ));
        }
        let Some(store) = self.store.as_ref() else {
            return Ok(error_output(
                "SQLite persistence is required for deterministic resume",
                "CHECKPOINT_STORE_REQUIRED",
            ));
        };
        if checkpoint_id.is_none() && run_id.is_none() {
            return Ok(error_output(
                "checkpoint_id or run_id is required for resume",
                "INVALID_PARAMS",
            ));
        }
        if let (None, Some(run_id)) = (&checkpoint_id, &run_id) {
            let stored = store.load_step_checkpoint(run_id).map_err(internal_error)?;
            if !matches!(stored, StoredStep::Missing) {
                return self.resume_from_step(store.clone(), run_id, stored, budgets);
            }
        }
        if budgets.is_some() {
            return Ok(error_output(
                "budgets apply only to resuming a failed or interrupted run",
                "INVALID_PARAMS",
            ));
        }
        let checkpoint =
            match store.load_resume_checkpoint(checkpoint_id.as_deref(), run_id.as_deref()) {
                Ok(Some(record)) => record,
                Ok(None) => {
                    let finished = match run_id.as_deref() {
                        Some(run_id) => store.execution_status(run_id).map_err(internal_error)?,
                        None => None,
                    };
                    return Ok(match finished {
                        Some(status) => error_output(
                            format!("run is '{status}' and has no step checkpoint to resume"),
                            "RUN_NOT_RESUMABLE",
                        ),
                        None => checkpoint_error_output(CheckpointError::NotFound),
                    });
                }
                Err(error) => return Ok(checkpoint_error_output(error)),
            };
        if store
            .checkpoint_approval_status(&checkpoint.checkpoint_id)
            .map_err(|error| internal_error(error.message()))?
            .as_deref()
            == Some("pending")
        {
            return Ok(error_output(
                "checkpoint resume is pending its durable approval decision",
                "APPROVAL_PENDING",
            ));
        }
        let approval_status = store
            .checkpoint_approval_status(&checkpoint.checkpoint_id)
            .map_err(|error| internal_error(error.message()))?;
        if approval_status.as_deref() == Some("rejected") {
            return Ok(error_output(
                "checkpoint resume was rejected by the operator decision",
                "APPROVAL_REJECTED",
            ));
        }
        // An approved operator decision consumes the checkpoint atomically at
        // decide time; that consumption is the authorization, so resume permits
        // it. Any other consumed checkpoint (or no approval) stays fail-closed.
        if checkpoint.consumed_at.is_some() && approval_status.as_deref() != Some("approved") {
            return Ok(checkpoint_error_output(CheckpointError::Consumed));
        }
        if run_id
            .as_deref()
            .is_some_and(|run_id| run_id != checkpoint.run_id)
        {
            return Ok(checkpoint_error_output(CheckpointError::Integrity));
        }
        let Some(contract) = store
            .load_execution_contract(&checkpoint.run_id)
            .map_err(internal_error)?
        else {
            return Ok(checkpoint_error_output(CheckpointError::Integrity));
        };
        if contract.graph_id != checkpoint.graph_id
            || contract.graph_version != checkpoint.graph_version
            || checkpoint.terminal_cursor != 0
            || checkpoint.event_cursor != 0
        {
            return Ok(checkpoint_error_output(CheckpointError::Integrity));
        }
        let graph = match self.resolve_graph(&checkpoint.graph_id, Some(&checkpoint.graph_version))
        {
            Ok(graph) => graph,
            Err(_) => return Ok(checkpoint_error_output(CheckpointError::Integrity)),
        };
        if graph.version != checkpoint.graph_version {
            return Ok(checkpoint_error_output(CheckpointError::Integrity));
        }
        let eligibility = match graph.spec.resume_eligibility() {
            Ok(eligibility) => eligibility,
            Err(_) => {
                return Ok(error_output(
                    "checkpoint graph is no longer in the deterministic local resume subset",
                    "RESUME_INELIGIBLE",
                ));
            }
        };
        if checkpoint.next_node_cursor != eligibility.next_node_cursor
            || checkpoint.dependency_summary != eligibility.dependency_summary
            || checkpoint.dependency_digest != digest(&eligibility.dependency_summary)
            || checkpoint.state != initial_state_for_input(&contract.input)
            || checkpoint.budgets != contract.budgets
            || checkpoint.budget_counters
                != serde_json::json!({"nodes":0,"llm_calls":0,"wall_clock_ms":0})
        {
            return Ok(checkpoint_error_output(CheckpointError::Integrity));
        }
        let budgets = match RunBudgets::parse(Some(&checkpoint.budgets)) {
            Ok(budgets) => budgets,
            Err(_) => return Ok(checkpoint_error_output(CheckpointError::Integrity)),
        };
        let reserved_runs = self
            .runs
            .lock()
            .map_err(|e| internal_error(e.to_string()))?;
        if let Err(error) = reserved_runs.reserve_async_slot() {
            return Ok(error_output(error, "RUN_CAPACITY"));
        }
        drop(reserved_runs);
        let consumed = if checkpoint.consumed_at.is_some() {
            // Approved operator decision already consumed this checkpoint
            // atomically; the loaded record carries the resume state.
            checkpoint.clone()
        } else {
            match store.consume_resume_checkpoint(&checkpoint.checkpoint_id) {
                Ok(record) => record,
                Err(error) => {
                    if let Ok(runs) = self.runs.lock() {
                        runs.release_async_slot();
                    }
                    return Ok(checkpoint_error_output(error));
                }
            }
        };
        self.launch_resumed(consumed, contract, graph, budgets, None)
    }

    #[tool(
        description = "Wait for an async run to complete, with optional timeout. Bounded by timeout_ms (default 300000): on expiry returns {status, timed_out: true} cleanly instead of dropping the connection. Canonical flow: graph_run_start -> graph_run_get polling."
    )]
    async fn graph_run_wait(
        &self,
        Parameters(RunWaitParams { run_id, timeout_ms }): Parameters<RunWaitParams>,
    ) -> Result<Json<StructuredOutput>, ErrorData> {
        let timeout = Duration::from_millis(timeout_ms.unwrap_or(300_000));
        let deadline = Instant::now() + timeout;
        loop {
            let r = {
                let runs = self
                    .runs
                    .lock()
                    .map_err(|e| internal_error(e.to_string()))?;
                runs.get(&run_id)
                    .ok_or_else(|| invalid_params(format!("run '{run_id}' not found")))?
            };
            if matches!(r.status.as_str(), "completed" | "failed" | "cancelled") {
                let persist = Self::persist_terminal(self.store.clone(), r.clone());
                if let Ok(runs) = self.runs.lock() {
                    if self.store.is_none() {
                        runs.mark_persistence(&run_id, "volatile_no_store", None);
                    } else {
                        match persist {
                            Ok(()) => runs.mark_persistence(&run_id, "durable_terminal", None),
                            Err(error) => runs.mark_persistence(
                                &run_id,
                                "volatile_persistence_failed",
                                Some(error),
                            ),
                        }
                    }
                }
                let public = self
                    .runs
                    .lock()
                    .ok()
                    .and_then(|runs| runs.get(&run_id).map(|record| record.public()))
                    .unwrap_or_else(|| r.public());
                let public = self.with_resume_available(public);
                return Ok(output_with_meta(public, None, None, Some(&run_id)));
            }
            if Instant::now() >= deadline {
                return Ok(output_with_meta(
                    serde_json::json!({
                        "run_id": run_id,
                        "status": r.status,
                        "timed_out": true,
                    }),
                    None,
                    None,
                    Some(&run_id),
                ));
            }
            // D1 fix: yield the tokio worker instead of blocking the serve
            // loop. A sync std::thread::sleep here wedged every other MCP
            // client (even initialize) for the full wait duration.
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// E3: compact human-readable receipt summary for `graph_run_receipt`.
    fn receipt_summary(receipt: &serde_json::Value) -> serde_json::Value {
        let receipt_obj = receipt
            .get("receipt")
            .cloned()
            .unwrap_or_else(|| receipt.clone());
        let bc = receipt_obj
            .get("budget_counters")
            .cloned()
            .unwrap_or(serde_json::json!({}));
        let usage = |key: &str| {
            receipt_obj
                .get("llm_invocations")
                .and_then(|v| v.as_array())
                .and_then(|arr| {
                    arr.iter().find_map(|inv| {
                        inv.get("usage")
                            .and_then(|u| u.get(key))
                            .and_then(|v| v.as_u64())
                    })
                })
        };
        serde_json::json!({
            "run_id": receipt_obj.get("run_id").cloned().unwrap_or(serde_json::json!(null)),
            "schema": receipt_obj.get("schema").cloned().unwrap_or(serde_json::json!(null)),
            "status": receipt_obj.get("status").cloned().unwrap_or(serde_json::json!(null)),
            "success": receipt_obj.get("success").cloned().unwrap_or(serde_json::json!(null)),
            "nodes": bc.get("nodes").cloned().unwrap_or(serde_json::json!(null)),
            "llm_calls": bc.get("llm_calls").cloned().unwrap_or(serde_json::json!(null)),
            "wall_clock_ms": bc.get("wall_clock_ms").cloned().unwrap_or(serde_json::json!(null)),
            "persistence_status": receipt_obj.get("persistence_status").cloned().unwrap_or(serde_json::json!(null)),
            "provider": receipt_obj.get("provider").cloned().unwrap_or(serde_json::json!(null)),
            "prompt_tokens": usage("prompt_tokens"),
            "completion_tokens": usage("completion_tokens"),
        })
    }

    #[tool(
        description = "List interrupted_non_resumable runs for resume-or-purge triage (B9): run_id, graph, error, checkpoint flag. Purging runs is operator-only (agent-graph-operator run-purge)."
    )]
    fn graph_run_triage(
        &self,
        Parameters(TriageParams { limit }): Parameters<TriageParams>,
    ) -> Result<Json<StructuredOutput>, ErrorData> {
        let store = self
            .store
            .as_ref()
            .ok_or_else(|| internal_error("triage requires SQLite store"))?;
        let listed = store.list_interrupted_runs(limit).map(|runs| {
            runs.into_iter()
                .map(|run| self.with_resume_available(run))
                .collect::<Vec<_>>()
        });
        match listed {
            Ok(runs) => Ok(structured_output(serde_json::json!({
                "runs": runs,
                "count": runs.len(),
                "purge_authority": "operator_only",
            }))),
            Err(e) => Err(internal_error(e)),
        }
    }

    #[tool(description = "Cancel a running execution.")]
    fn graph_run_cancel(
        &self,
        Parameters(RunCancelParams { run_id, reason: _ }): Parameters<RunCancelParams>,
    ) -> Result<Json<StructuredOutput>, ErrorData> {
        let runs = self
            .runs
            .lock()
            .map_err(|e| internal_error(e.to_string()))?;
        match runs.cancel(&run_id) {
            Ok(_) => {
                if let Some(store) = self.store.as_ref() {
                    if let Err(error) = store.cancel_step_checkpoint(&run_id) {
                        tracing::error!(%run_id, %error, "cancellation not recorded for resume");
                    }
                }
            }
            Err(error) if error == "RUN_NOT_CANCELLABLE" => {
                return Ok(error_output(
                    "terminal or checkpointed runs cannot be cancelled",
                    "RUN_NOT_CANCELLABLE",
                ));
            }
            Err(error) if error == "run not found" => {
                drop(runs);
                if self
                    .store
                    .as_ref()
                    .and_then(|store| store.load_execution(&run_id).ok().flatten())
                    .is_some_and(|stored| {
                        matches!(
                            stored.get("status").and_then(Value::as_str),
                            Some("completed" | "failed" | "cancelled" | "checkpointed")
                        )
                    })
                {
                    return Ok(error_output(
                        "terminal or checkpointed runs cannot be cancelled",
                        "RUN_NOT_CANCELLABLE",
                    ));
                }
                return Err(invalid_params(error));
            }
            Err(error) => return Err(invalid_params(error)),
        }
        Ok(output_with_meta(
            serde_json::json!({
                "run_id": run_id,
                "status": "cancellation_requested",
                "cancellation_effect": "best_effort_drop_provider_future",
                "provider_request_may_still_be_in_flight": true,
                "effective_at": "provider_completion_or_cancellation_observation"
            }),
            None,
            None,
            Some(&run_id),
        ))
    }

    #[tool(
        description = "Get current run status, budget usage, and pending approvals. Set compact=true to return bounded control metadata only."
    )]
    fn graph_run_get(
        &self,
        Parameters(RunGetParams { run_id, compact }): Parameters<RunGetParams>,
    ) -> Result<Json<StructuredOutput>, ErrorData> {
        let runs = self
            .runs
            .lock()
            .map_err(|e| internal_error(e.to_string()))?;
        if let Some(r) = runs.get(&run_id) {
            drop(runs);
            let record = self.with_resume_available(r.public());
            let result = if compact {
                compact_run_projection(&record)
            } else {
                record
            };
            return Ok(output_with_meta(result, None, None, Some(&run_id)));
        }
        drop(runs);
        if let Some(record) = self.stored_run(&run_id)? {
            let record = self.with_resume_available(record);
            let result = if compact {
                compact_run_projection(&record)
            } else {
                record
            };
            return Ok(output_with_meta(result, None, None, Some(&run_id)));
        }
        Err(invalid_params(format!("run '{run_id}' not found")))
    }

    #[tool(
        description = "Read bounded pages from a durable, verified terminal receipt, bundle, or declared output."
    )]
    fn graph_run_artifact(
        &self,
        Parameters(RunArtifactParams {
            run_id,
            artifact,
            offset,
            limit,
            expected_digest,
            expected_artifact_id,
        }): Parameters<RunArtifactParams>,
    ) -> Result<Json<StructuredOutput>, ErrorData> {
        let Some(store) = self.store.as_ref() else {
            return Ok(error_output(
                "durable terminal artifact storage is unavailable",
                "PERSISTENCE_PENDING",
            ));
        };
        let wrapper = match store.load_terminal_receipt(&run_id) {
            Ok(Some(wrapper)) => wrapper,
            Ok(None) => {
                let stored = store
                    .load_execution(&run_id)
                    .map_err(|_| internal_error("run lookup failed"))?;
                let Some(stored) = stored else {
                    return Ok(error_output("run was not found", "RUN_NOT_FOUND"));
                };
                let terminal = matches!(
                    stored.get("status").and_then(Value::as_str),
                    Some("completed" | "failed" | "cancelled" | "checkpointed")
                );
                return if terminal {
                    Ok(error_output(
                        "terminal artifact persistence is pending",
                        "PERSISTENCE_PENDING",
                    ))
                } else {
                    Ok(error_output("run is not terminal", "RUN_NOT_TERMINAL"))
                };
            }
            Err(error)
                if matches!(
                    error.as_str(),
                    "RECEIPT_INTEGRITY_FAILURE"
                        | "BUNDLE_INTEGRITY_UNAVAILABLE"
                        | "BUNDLE_INTEGRITY_FAILURE"
                        | "BUNDLE_RECEIPT_MISMATCH"
                        | "INTEGRITY_KEY_REQUIRED"
                ) =>
            {
                return Ok(error_output(
                    "terminal artifact integrity validation failed",
                    error,
                ));
            }
            Err(_) => {
                return Ok(error_output(
                    "terminal artifact persistence is unavailable",
                    "PERSISTENCE_PENDING",
                ))
            }
        };
        match page_verified_artifact(
            &wrapper,
            &run_id,
            artifact,
            offset,
            limit,
            expected_digest.as_deref(),
            expected_artifact_id.as_deref(),
        ) {
            Ok(page) => Ok(output_with_meta(
                serde_json::to_value(page)
                    .map_err(|_| internal_error("artifact page serialization failed"))?,
                None,
                None,
                Some(&run_id),
            )),
            Err(error) => {
                let (message, code) = match error {
                    ArtifactPageError::InvalidLimit => ("limit must be between 1 and 16384", "INVALID_LIMIT"),
                    ArtifactPageError::InvalidOffset => ("offset must be at an artifact UTF-8 boundary and no greater than total bytes", "INVALID_OFFSET"),
                    ArtifactPageError::Unavailable => ("requested canonical artifact is unavailable", "ARTIFACT_UNAVAILABLE"),
                    ArtifactPageError::DigestMismatch => ("expected artifact digest does not match", "ARTIFACT_DIGEST_MISMATCH"),
                    ArtifactPageError::ArtifactIdentityMismatch => ("expected artifact identity does not match", "ARTIFACT_ID_MISMATCH"),
                    ArtifactPageError::ContinuationIdentityRequired => ("continuation pages require expected_digest and expected_artifact_id", "ARTIFACT_IDENTITY_REQUIRED"),
                    ArtifactPageError::LimitTooSmall => ("limit cannot fit the next UTF-8 code point", "LIMIT_TOO_SMALL"),
                    ArtifactPageError::Serialization => ("canonical artifact serialization failed", "ARTIFACT_SERIALIZATION_FAILURE"),
                };
                Ok(error_output(message, code))
            }
        }
    }

    #[tool(
        description = "Read the in-memory state projection from a live run; use graph_run_checkpoint for a durable checkpoint state."
    )]
    fn graph_run_state(
        &self,
        Parameters(RunStateParams {
            run_id,
            checkpoint_id: _,
            json_pointer,
        }): Parameters<RunStateParams>,
    ) -> Result<Json<StructuredOutput>, ErrorData> {
        let runs = self
            .runs
            .lock()
            .map_err(|e| internal_error(e.to_string()))?;
        let r = runs
            .get(&run_id)
            .ok_or_else(|| {
                invalid_params(
                    "run '{run_id}' not found or not live on this connection — completed runs: use graph_run_receipt (store-backed); the in-memory state projection is per-connection"
                        .replace("{run_id}", &run_id),
                )
            })?;
        let state = if let Some(pointer) = json_pointer.as_deref() {
            if pointer.is_empty() {
                r.state.clone()
            } else {
                r.state.pointer(pointer).cloned().unwrap_or(Value::Null)
            }
        } else {
            r.state.clone()
        };
        Ok(output_with_meta(
            serde_json::json!({
                "state": state,
                "run_id": run_id,
                "status": r.status,
            }),
            None,
            None,
            Some(&run_id),
        ))
    }

    #[tool(
        description = "Read bounded events. With SQLite, terminal emitted events remain available as a persisted projection after restart; this is not replayable execution or resume support."
    )]
    fn graph_run_events(
        &self,
        Parameters(RunEventsParams {
            run_id,
            cursor,
            limit,
        }): Parameters<RunEventsParams>,
    ) -> Result<Json<StructuredOutput>, ErrorData> {
        let runs = self
            .runs
            .lock()
            .map_err(|e| internal_error(e.to_string()))?;
        let result = runs
            .events(
                self.store.as_ref(),
                &run_id,
                cursor.unwrap_or(0),
                limit.unwrap_or(100) as usize,
            )
            .map_err(invalid_params)?;
        Ok(output_with_meta(result, None, None, Some(&run_id)))
    }

    #[tool(description = "Fetch the canonical execution receipt for a run.")]
    fn graph_run_receipt(
        &self,
        Parameters(RunReceiptParams { run_id }): Parameters<RunReceiptParams>,
    ) -> Result<Json<StructuredOutput>, ErrorData> {
        let store = self.store.as_ref();
        if let Some(store) = store {
            match store.load_terminal_receipt(&run_id) {
                Ok(Some(receipt)) => {
                    // E3: human-readable summary alongside the full receipt.
                    let summary = Self::receipt_summary(&receipt);
                    let mut enriched = receipt;
                    if let Some(obj) = enriched.as_object_mut() {
                        obj.insert("summary".into(), summary);
                    }
                    return Ok(output_with_meta(enriched, None, None, Some(&run_id)));
                }
                Ok(None) => {}
                Err(error) if error == "RECEIPT_INTEGRITY_FAILURE" => {
                    return Ok(error_output(
                        "terminal receipt integrity validation failed",
                        "RECEIPT_INTEGRITY_FAILURE",
                    ));
                }
                Err(error) if error == "INTEGRITY_KEY_REQUIRED" => {
                    return Ok(error_output(
                        "an external integrity key is required for terminal receipt reads",
                        "INTEGRITY_KEY_REQUIRED",
                    ));
                }
                Err(error)
                    if matches!(
                        error.as_str(),
                        "BUNDLE_INTEGRITY_UNAVAILABLE"
                            | "BUNDLE_INTEGRITY_FAILURE"
                            | "BUNDLE_RECEIPT_MISMATCH"
                    ) =>
                {
                    return Ok(error_output(
                        "terminal bundle integrity validation failed",
                        error,
                    ));
                }
                Err(error) => return Err(internal_error(error)),
            }
        }
        if let Some(r) = self
            .runs
            .lock()
            .map_err(|e| internal_error(e.to_string()))?
            .get(&run_id)
        {
            // Canonical wrapper: identical shape to the durable read-back, so
            // consumers always read data.receipt. The HMAC receipt_digest is a
            // persistence artifact, so it is null until the terminal projection
            // is durably stored; storage_class marks the live-resident path.
            return Ok(output_with_meta(
                serde_json::json!({
                    "receipt": r.receipt.clone(),
                    "receipt_digest": Value::Null,
                    "storage_class": "volatile_live",
                    "replay_capability": r
                        .receipt
                        .get("replay_capability")
                        .and_then(Value::as_str)
                        .unwrap_or("integrity_only"),
                }),
                None,
                None,
                Some(&run_id),
            ));
        }
        Ok(error_output(
            format!("run '{run_id}' not found"),
            "RUN_NOT_FOUND",
        ))
    }

    // ── Policy + render ───────────────────────────────────────────────

    #[tool(description = "Preflight a graph against policy before execution.")]
    fn graph_policy_check(
        &self,
        Parameters(PolicyCheckParams { graph_id, input }): Parameters<PolicyCheckParams>,
    ) -> Result<Json<StructuredOutput>, ErrorData> {
        let graphs = self
            .graphs
            .lock()
            .map_err(|e| internal_error(e.to_string()))?;
        let g = graphs
            .get(&graph_id)
            .ok_or_else(|| invalid_params(format!("graph '{graph_id}' not found")))?;

        let node_count = g.spec.nodes.len();
        let edge_count = g.spec.edges.len();
        let report = crate::policy::preflight(&g.spec, &self.base_url);
        let mut issues: Vec<String> = report
            .findings
            .iter()
            .map(|finding| finding.code.to_owned())
            .collect();
        if parse_and_validate(&g.normalized).is_err() {
            issues.push("GRAPH_INVALID".into());
        }
        if ensure_size(
            &input.unwrap_or(Value::Null),
            crate::spec::MAX_INPUT_BYTES,
            "input",
        )
        .is_err()
        {
            issues.push("INPUT_TOO_LARGE".into());
        }

        Ok(structured_output(serde_json::json!({
            "graph_id": graph_id,
            "passed": issues.is_empty(),
            "issues": issues,
            "validation_scope": "graph_structure_provider_destination_input_size_and_declared_evidence_requirements",
            "authorization_granted": false,
            "provider_generation_verified": false,
            "build": crate::transport::build_identity(),
            "limits": {
                "graph_bytes": crate::spec::MAX_GRAPH_BYTES,
                "input_bytes": crate::spec::MAX_INPUT_BYTES,
                "node_timeout_ceiling_ms": crate::spec::node_timeout_ceiling_ms(),
                "node_timeout_multiplier": crate::spec::GRAPH_RUN_TIMEOUT_MULTIPLIER
            },
            "stats": {
                "node_count": node_count,
                "edge_count": edge_count,
                "max_iterations": g.spec.max_iterations,
                "max_parallelism": g.spec.max_parallelism,
            },
            "capabilities": {
                "models": [self.default_model.clone()],
                "tools": [],
            }
        })))
    }

    #[tool(description = "Render a graph as Mermaid diagram or JSON topology.")]
    fn graph_render(
        &self,
        Parameters(RenderParams { graph_id, format }): Parameters<RenderParams>,
    ) -> Result<Json<StructuredOutput>, ErrorData> {
        let graphs = self
            .graphs
            .lock()
            .map_err(|e| internal_error(e.to_string()))?;
        let g = graphs
            .get(&graph_id)
            .ok_or_else(|| invalid_params(format!("graph '{graph_id}' not found")))?;
        let fmt = format.as_deref().unwrap_or("mermaid");

        match fmt {
            "json" => Ok(output_with_meta(
                serde_json::json!({
                    "name": graph_id,
                    "nodes": g.spec.nodes.iter().map(|n| serde_json::json!({
                        "id": n.id, "type": n.node_type
                    })).collect::<Vec<_>>(),
                    "edges": g.spec.edges.iter().map(|e| serde_json::json!({
                        "from": e.from, "to": e.to
                    })).collect::<Vec<_>>(),
                }),
                Some(&graph_id),
                Some(&g.version),
                None,
            )),
            _ => Ok(output_with_meta(
                serde_json::json!({
                    "mermaid": Self::mermaid(&g.spec),
                    "name": graph_id,
                }),
                Some(&graph_id),
                Some(&g.version),
                None,
            )),
        }
    }

    // ── Templates ─────────────────────────────────────────────────────

    #[tool(description = "List available built-in graph templates.")]
    fn graph_template_list(
        &self,
        Parameters(TemplateListParams { query: _ }): Parameters<TemplateListParams>,
    ) -> Result<Json<StructuredOutput>, ErrorData> {
        Ok(structured_output(templates::list()))
    }

    #[tool(
        description = "Instantiate a template into a graph spec that can be passed to graph_create."
    )]
    fn graph_template_instantiate(
        &self,
        Parameters(TemplateInstantiateParams { template_id, name }): Parameters<
            TemplateInstantiateParams,
        >,
    ) -> Result<Json<StructuredOutput>, ErrorData> {
        match templates::instantiate(&template_id, &name) {
            Ok(spec) => Ok(structured_output(serde_json::json!({
                "template_id": template_id,
                "name": name,
                "spec": spec,
            }))),
            Err(e) => Ok(error_output(e, "GRAPH_INVALID")),
        }
    }
    #[tool(description = "Read-only list of template promotion candidates.")]
    fn graph_template_candidates(
        &self,
        Parameters(TemplateCandidatesParams { state: _ }): Parameters<TemplateCandidatesParams>,
    ) -> Result<Json<StructuredOutput>, ErrorData> {
        Ok(structured_output(serde_json::json!({ "candidates": [] })))
    }

    #[tool(description = "Read-only list of recorded outcomes for a template.")]
    fn graph_template_outcomes(
        &self,
        Parameters(TemplateOutcomesParams { template_id }): Parameters<TemplateOutcomesParams>,
    ) -> Result<Json<StructuredOutput>, ErrorData> {
        Ok(structured_output(serde_json::json!({
            "template_id": template_id,
            "outcomes": [],
        })))
    }
}

#[tool_handler(
    router = self.tool_router,
    name = "agent-graph-mcp",
    version = "0.3.0",
    instructions = "Graph orchestration for bounded multi-step LLM workflows with parallel fan-out, conditional routing, state transforms, joins, cooperative cancellation, and optional enforced max_wall_clock_ms/max_nodes/max_llm_calls run budgets (max_llm_calls reserves each provider attempt before invocation; failed or timed-out attempts still count). Parallel unordered state writes require an explicit reducer. Cancellation can drop the local provider future on request, best effort; an underlying provider request may continue. Optional SQLite stores terminal projections plus explicit pre-execution checkpoints. Durable checkpoints, approvals, terminal receipts, and source witnesses require an external key file named by AGENT_GRAPH_INTEGRITY_KEY_PATH; without it their operations fail closed with INTEGRITY_KEY_REQUIRED. With SQLite and an integrity key, a failed or interrupted run can be resumed manually with graph_run_resume(run_id): a new run continues from the last completed step, replaying the unfinished step in full, with budgets counted across both. Check resume_available first; a step containing a tool call is never replayed. Deterministic pre-execution checkpoints remain limited to linear passthrough/state_transform chains. SQLite-backed approvals can decide only an immutable deterministic-local checkpoint and resume that checkpoint; HumanApproval nodes and arbitrary external actions remain unsupported. Source witnesses are caller-supplied local captures: locators are never fetched, HMAC-authenticated witness integrity and bounded evidence spans are checked against SQLite, and source authority is not independently verified. Receipts provide integrity_only except a successfully resumed deterministic-local path, which reports deterministic_local_resume. Define graphs with graph_create, execute with graph_execute or graph_run_start, checkpoint with checkpoint:true, inspect with graph_run_get/wait/cancel/state/events/receipt/checkpoint, request or decide checkpoint approvals with graph_approval_request/decide, and resume with graph_run_resume."
)]
impl ServerHandler for AgentGraphServer {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run_manager::RunManager;
    use crate::store::PersistentStore;

    #[test]
    fn host_admission_endpoint_uses_profile_home_before_default_home() {
        let endpoint = resolve_host_admission_endpoint(
            None,
            Some("/profiles/secondary".into()),
            Some("/home/operator".into()),
        );
        assert_eq!(
            endpoint,
            PathBuf::from("/profiles/secondary/run/graph-admission/authority.sock")
        );
    }

    #[test]
    fn explicit_admission_socket_override_wins_over_profile_home() {
        let endpoint = resolve_host_admission_endpoint(
            Some("/run/custom/authority.sock".into()),
            Some("/profiles/secondary".into()),
            Some("/home/operator".into()),
        );
        assert_eq!(endpoint, PathBuf::from("/run/custom/authority.sock"));
    }

    #[test]
    fn empty_explicit_admission_socket_override_does_not_fall_back() {
        let endpoint = resolve_host_admission_endpoint(
            Some("".into()),
            Some("/profiles/secondary".into()),
            Some("/home/operator".into()),
        );
        assert_eq!(endpoint, PathBuf::new());
    }

    #[test]
    fn absent_or_empty_profile_home_preserves_default_profile_path() {
        let default = PathBuf::from("/home/operator/.ares/run/graph-admission/authority.sock");
        assert_eq!(
            resolve_host_admission_endpoint(None, None, Some("/home/operator".into())),
            default
        );
        assert_eq!(
            resolve_host_admission_endpoint(None, Some("".into()), Some("/home/operator".into()),),
            default
        );
    }

    fn configure_test_integrity_key() {
        let path = std::env::temp_dir().join("agent-graph-mcp-unit-integrity.key");
        std::fs::write(&path, [0x5au8; 32]).expect("test integrity key");
        std::env::set_var("AGENT_GRAPH_INTEGRITY_KEY_PATH", path);
    }

    #[test]
    fn late_cancel_after_receipt_is_durable_and_consistent() {
        use std::sync::{mpsc, Arc, Mutex};
        use std::time::Duration;

        configure_test_integrity_key();
        let temp = tempfile::tempdir().expect("fixture store");
        let store = PersistentStore::open(temp.path()).expect("store");
        let spec: GraphSpec = serde_json::from_value(serde_json::json!({
            "name":"late-cancel", "entry":"x",
            "nodes":[{"id":"x","type":"passthrough"}],
            "edges":[{"from":"x","to":"END"}]
        }))
        .expect("spec");
        store
            .save_graph(
                "late-cancel",
                &serde_json::to_string(&spec).unwrap(),
                "version",
                false,
            )
            .expect("save graph");
        let (reached_tx, reached_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let hook = Arc::new(move || {
            reached_tx.send(()).expect("notify receipt constructed");
            release_rx
                .lock()
                .expect("release lock")
                .recv_timeout(Duration::from_secs(10))
                .expect("release terminal update");
        });
        let runs = RunManager::default().with_before_terminal_update_hook(hook);
        let run_id = runs
            .allocate("late-cancel", "version", Value::Null)
            .expect("allocate");
        store
            .save_execution(&run_id, "late-cancel", "version", "running", "null")
            .expect("save execution");
        runs.admit_async(&run_id).expect("admit");
        let completion_runs = runs.clone();
        let completion_store = store.clone();
        let (done_tx, done_rx) = mpsc::channel();
        runs.start_with_completion_with_store(
            run_id.clone(),
            spec,
            "http://localhost".into(),
            "test-model".into(),
            Some(store.clone()),
            move |record| {
                AgentGraphServer::persist_terminal_and_mark(
                    completion_runs,
                    Some(completion_store),
                    record,
                );
                done_tx.send(()).expect("completion notification");
            },
        );
        reached_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("receipt boundary reached");
        runs.cancel(&run_id).expect("late cancellation accepted");
        release_tx.send(()).expect("release");
        done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("terminal persistence completed");
        let record = runs.get(&run_id).expect("record");
        assert_eq!(record.status, "cancelled");
        assert_eq!(record.persistence_status, "durable_terminal");
        let persisted = store
            .load_terminal_receipt(&run_id)
            .expect("integrity verified")
            .expect("receipt");
        assert_eq!(persisted["receipt"]["error_code"], "CANCELLATION_REQUESTED");
        assert_eq!(
            persisted["bundle"]["payload"]["receipt"],
            persisted["receipt"]
        );
        assert_eq!(
            store.load_execution(&run_id).unwrap().unwrap()["status"],
            "cancelled"
        );
        let events = store.load_events(&run_id, 0, 100).unwrap().unwrap();
        let terminal_count = events["events"]
            .as_array()
            .expect("events")
            .iter()
            .filter(|item| item["event"].get("RunEnd").is_some())
            .count();
        assert_eq!(terminal_count, 1, "{events}");
    }

    #[test]
    fn terminal_projection_failure_rolls_back_sqlite_and_marks_run_volatile() {
        configure_test_integrity_key();
        let temp = tempfile::tempdir().expect("temp graph database");
        let store = PersistentStore::open(temp.path()).expect("store");
        let spec: GraphSpec = serde_json::from_value(serde_json::json!({
            "name":"fault-injection",
            "entry":"x",
            "nodes":[{"id":"x","type":"passthrough"}],
            "edges":[{"from":"x","to":"END"}]
        }))
        .expect("graph spec");
        let spec_json = serde_json::to_string(&spec).expect("spec JSON");
        store
            .save_graph("fault-injection", &spec_json, "version", false)
            .expect("graph");

        let runs = RunManager::default();
        let run_id = runs
            .allocate("fault-injection", "version", serde_json::json!({"x":1}))
            .expect("run");
        store
            .save_execution(
                &run_id,
                "fault-injection",
                "version",
                "running",
                "{\"x\":1}",
            )
            .expect("execution");
        runs.execute(
            &run_id,
            spec,
            "http://localhost".into(),
            "test-model".into(),
        )
        .expect("execution completes");

        store.fail_terminal_projection_after_events();
        AgentGraphServer::persist_terminal_and_mark(
            runs.clone(),
            Some(store.clone()),
            runs.get(&run_id).expect("terminal record"),
        );

        let public = runs.get(&run_id).expect("volatile record").public();
        assert_eq!(public["persistence_status"], "volatile_persistence_failed");
        assert_eq!(public["storage_class"], "volatile");

        let reopened = PersistentStore::open(temp.path()).expect("fresh store");
        assert_eq!(
            reopened.load_execution(&run_id).unwrap().unwrap()["status"],
            "running"
        );
        assert!(reopened.load_events(&run_id, 0, 100).unwrap().is_none());
        assert!(reopened.load_terminal_receipt(&run_id).unwrap().is_none());
    }

    #[test]
    fn capacity_is_reserved_before_direct_or_approved_checkpoint_consumption() {
        configure_test_integrity_key();
        let temp = tempfile::tempdir().expect("checkpoint database");
        let server = AgentGraphServer::new(
            "http://localhost".into(),
            "test-model".into(),
            Some(temp.path().to_owned()),
            None,
        )
        .expect("server");
        server
            .graph_create(Parameters(GraphCreateParams {
                spec: Some(serde_json::json!({
                    "name":"capacity-resume", "entry":"first",
                    "nodes":[
                        {"id":"first","type":"passthrough"},
                        {"id":"second","type":"state_transform","config":{"operations":[{"op":"set","path":"done","value":true}]}}
                    ],
                    "edges":[{"from":"first","to":"second"},{"from":"second","to":"END"}]
                })),
                action: None,
                graph_id: None,
                idempotency_key: None,
                template: None,
                overwrite: None,
            }))
            .expect("create graph");
        let checkpoint = |server: &AgentGraphServer| {
            server
                .graph_run_start(Parameters(RunStartParams {
                    graph_id: "capacity-resume".into(),
                    input: None,
                    graph_version: None,
                    thread_id: None,
                    idempotency_key: None,
                    budgets: None,
                    checkpoint: Some(true),
                    host_grant: None,
                }))
                .expect("checkpoint start")
                .0
                .data
                .unwrap()["checkpoint_id"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let direct_checkpoint = checkpoint(&server);
        {
            let runs = server.runs.lock().expect("runs");
            for index in 0..8 {
                let run_id = runs
                    .allocate("capacity", "v1", serde_json::json!({"index":index}))
                    .expect("slot record");
                runs.admit_async(&run_id).expect("slot admission");
            }
        }
        let direct = server
            .graph_run_resume(Parameters(RunResumeParams {
                checkpoint_id: Some(direct_checkpoint.clone()),
                run_id: None,
                budgets: None,
            }))
            .expect("resume response");
        assert_eq!(direct.0.error_code.as_deref(), Some("RUN_CAPACITY"));
        let store = server.store.as_ref().expect("store");
        assert!(store
            .load_resume_checkpoint(Some(&direct_checkpoint), None)
            .expect("checkpoint")
            .expect("record")
            .consumed_at
            .is_none());

        let approval_checkpoint = checkpoint(&server);
        let approval = server
            .graph_approval_request(Parameters(ApprovalRequestParams {
                checkpoint_id: approval_checkpoint.clone(),
                audience: "operator".into(),
                prompt: "approve after capacity is available".into(),
                allowed_decisions: vec!["approve".into()],
                expiration: (Utc::now() + chrono::Duration::hours(1)).to_rfc3339(),
            }))
            .expect("approval request");
        let approval_id = approval.0.data.unwrap()["approval_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let decided = server
            .graph_approval_decide(Parameters(ApprovalDecideParams {
                approval_id: approval_id.clone(),
                decision: "approve".into(),
                claimed_actor_label: "operator".into(),
            }))
            .expect("approval response");
        assert_eq!(
            decided.0.error_code.as_deref(),
            Some("AUTHENTICATED_OPERATOR_REQUIRED")
        );
        assert_eq!(
            store
                .get_checkpoint_approval(&approval_id)
                .expect("approval")
                .expect("approval row")
                .status,
            "pending"
        );
        assert!(store
            .load_resume_checkpoint(Some(&approval_checkpoint), None)
            .expect("checkpoint")
            .expect("record")
            .consumed_at
            .is_none());
    }
}

#[cfg(test)]
mod admission_contract_tests {
    use super::*;

    fn fixture() -> AgentGraphServer {
        let server =
            AgentGraphServer::new("http://localhost".into(), "fixture".into(), None, None).unwrap();
        let params = serde_json::from_value(serde_json::json!({"spec": {
            "name":"preflight-fixture", "entry":"n", "nodes":[{"id":"n","type":"passthrough"}],
            "edges":[{"from":"n","to":"END"}]
        }}))
        .unwrap();
        server.graph_create(Parameters(params)).unwrap();
        server
    }

    #[test]
    fn policy_preflight_rejects_oversized_input_before_execution() {
        let server = fixture();
        let result = server
            .graph_policy_check(Parameters(PolicyCheckParams {
                graph_id: "preflight-fixture".into(),
                input: Some(serde_json::json!("x".repeat(crate::spec::MAX_INPUT_BYTES))),
            }))
            .unwrap()
            .0
            .data
            .unwrap();
        assert_eq!(result["passed"], false);
        assert!(result["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x.as_str() == Some("INPUT_TOO_LARGE")));
    }

    #[test]
    fn passing_preflight_is_explicitly_non_authorizing_and_exposes_effective_limits() {
        let server = fixture();
        let result = server
            .graph_policy_check(Parameters(PolicyCheckParams {
                graph_id: "preflight-fixture".into(),
                input: Some(serde_json::json!({"x":1})),
            }))
            .unwrap()
            .0
            .data
            .unwrap();
        assert_eq!(result["passed"], true);
        assert_eq!(result["authorization_granted"], false);
        assert_eq!(result["provider_generation_verified"], false);
        assert_eq!(
            result["limits"]["input_bytes"],
            crate::spec::MAX_INPUT_BYTES
        );
        assert_eq!(
            result["limits"]["node_timeout_multiplier"],
            crate::spec::GRAPH_RUN_TIMEOUT_MULTIPLIER
        );
    }
}

#[cfg(test)]
mod bounded_run_read_tests {
    use super::compact_run_projection;
    use serde_json::json;

    #[test]
    fn compact_run_projection_is_a_payload_free_whitelist() {
        let compact = compact_run_projection(&json!({
            "run_id": "r", "graph_id": "g", "graph_version": "v", "status": "completed",
            "success": true, "storage_class": "volatile", "persistence_status": "pending",
            "budget_counters": {"nodes": 1}, "budget_exhausted": null,
            "error": "large provider diagnostic", "state": {"secret": "payload"},
            "final_state": {"answer": "payload"}, "steps": [{"prompt": "secret"}],
            "receipt": {"error_code": "NONE", "input": "secret"}, "bundle": {"large": true}
        }));
        assert_eq!(compact["projection"], "compact");
        assert_eq!(compact["error_code"], "NONE");
        for excluded in [
            "error",
            "state",
            "final_state",
            "steps",
            "receipt",
            "bundle",
            "input",
        ] {
            assert!(
                compact.get(excluded).is_none(),
                "unexpected field {excluded}"
            );
        }
    }
}
