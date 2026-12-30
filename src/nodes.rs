use std::collections::HashMap;
use std::process::{ExitStatus, Stdio};
use std::sync::{
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    Arc, Mutex,
};

use async_trait::async_trait;
use llm_pipeline::payload::Payload;
use llm_pipeline::{ExecCtx, LlmCall, LlmConfig};
use ri_agent_graph::command::{Command, Navigation, NodeOutput};
use ri_agent_graph::config::GraphConfig;
use ri_agent_graph::error::{AgentGraphError, Result};
use ri_agent_graph::node::Node;
use ri_agent_graph::state::AgentState;
use serde::Deserialize;
use serde_json::{Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command as TokioCommand;
use tokio::sync::Notify;

use crate::evidence::validate_research_evidence;
use crate::model_executor::ExecutorHandle;
use crate::step_checkpoint::StepRecorder;
use crate::tool_exec::ToolExecContext;

#[derive(Clone)]
pub struct RunContext {
    pub cancelled: Arc<AtomicBool>,
    pub cancellation: Arc<Notify>,
    /// Opaque host authority reference and its immutable run binding. Never
    /// included in graph state, prompts, receipts, or public run projections.
    pub host_grant: Option<Value>,
    pub run_id: String,
    pub graph_id: String,
    pub graph_version: String,
    /// Shared pre-invocation attempt counter. Incremented atomically for every
    /// provider attempt, including attempts that later fail or time out.
    pub llm_calls: Arc<AtomicU64>,
    /// Run-scoped cap on provider attempts; None means unlimited.
    pub max_llm_calls: Option<u64>,
    /// Run-scoped cap on actual node executions, including parallel branches.
    pub node_calls: Arc<AtomicU64>,
    pub max_nodes: Option<u64>,
    /// Persists reservations so a resumed run cannot spend them twice.
    pub recorder: Option<StepRecorder>,
    /// Optional model invocation executor for local backends.
    pub executor: ExecutorHandle,
    /// Shared typed ledger of observed invocations for the terminal receipt.
    pub llm_invocations: Arc<Mutex<Vec<Value>>>,
    /// Optional subgraph executor provided by the host (server/run manager).
    /// When None, subgraph nodes fail with an explicit error.
    pub subgraph: Option<SubgraphExecutor>,
    /// Shared nesting depth counter for subgraph-in-subgraph recursion guards.
    pub subgraph_depth: Arc<AtomicU32>,
    /// Maximum allowed subgraph nesting depth.
    pub subgraph_limit: u32,
}

/// Host-provided subgraph runner: (graph_name, input_value, depth) -> terminal output value.
/// The runner returns a future so sub-executions can be awaited inside the engine's
/// async runtime without blocking (block_on is illegal on a runtime worker thread).
pub type SubgraphFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = std::result::Result<Value, String>> + Send>>;
pub type SubgraphRunner = Arc<dyn Fn(String, Value, u32) -> SubgraphFuture + Send + Sync>;

#[derive(Clone)]
pub struct SubgraphExecutor {
    pub inner: SubgraphRunner,
}

impl std::fmt::Debug for SubgraphExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubgraphExecutor").finish_non_exhaustive()
    }
}

fn reserve_counter(counter: &AtomicU64, limit: Option<u64>, code: &str) -> Result<u64> {
    reserve_counter_with_hook(counter, limit, code, || {})
}

fn reserve_counter_with_hook(
    counter: &AtomicU64,
    limit: Option<u64>,
    code: &str,
    before_exchange: impl Fn(),
) -> Result<u64> {
    let mut used = counter.load(Ordering::SeqCst);
    loop {
        if limit.is_some_and(|limit| used >= limit) {
            return Err(AgentGraphError::PayloadError(code.to_owned()));
        }
        let next = used
            .checked_add(1)
            .ok_or_else(|| AgentGraphError::PayloadError(code.to_owned()))?;
        before_exchange();
        match counter.compare_exchange_weak(used, next, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return Ok(next),
            Err(current) => used = current,
        }
    }
}

impl RunContext {
    fn check(&self) -> Result<()> {
        if self.cancelled.load(Ordering::SeqCst) {
            Err(AgentGraphError::Cancelled)
        } else {
            Ok(())
        }
    }

    /// Atomically reserve one provider-attempt slot BEFORE any provider call,
    /// so failed and timed-out attempts still count and concurrent nodes cannot
    /// race past the budget. A denied attempt leaves the counter unchanged.
    pub fn reserve_llm_attempt(&self) -> Result<u64> {
        let used = reserve_counter(&self.llm_calls, self.max_llm_calls, "BUDGET_EXHAUSTED")?;
        if let Some(recorder) = &self.recorder {
            recorder.note_usage(Some(used), None);
            ensure_recordable(recorder)?;
        }
        Ok(used)
    }

    pub fn reserve_node(&self) -> Result<u64> {
        let used = reserve_counter(&self.node_calls, self.max_nodes, "MAX_NODES_EXCEEDED")?;
        if let Some(recorder) = &self.recorder {
            recorder.note_usage(None, Some(used));
            ensure_recordable(recorder)?;
        }
        Ok(used)
    }

    /// Obtain a fresh owner claim immediately before every provider attempt.
    /// A configured route or static host_grant field is not permission.
    pub async fn authorize_host_provider(
        &self,
        node_id: &str,
        attempt: u64,
        model: &str,
        requested_effort: &str,
    ) -> Result<()> {
        let Some(grant) = self.host_grant.as_ref() else {
            return Ok(());
        };
        let reference = grant
            .get("reference")
            .and_then(Value::as_str)
            .ok_or_else(|| AgentGraphError::PayloadError("HOST_GRANT_INVALID".into()))?;
        let route = grant
            .get("execution_route")
            .cloned()
            .ok_or_else(|| AgentGraphError::PayloadError("HOST_GRANT_INVALID".into()))?;
        if route.get("model").and_then(Value::as_str) != Some(model) {
            return Err(AgentGraphError::PayloadError(
                "HOST_GRANT_ROUTE_MISMATCH".into(),
            ));
        }
        let request = serde_json::json!({
            "schema": crate::server::HOST_ADMISSION_SCHEMA,
            "reference": reference,
            "stage": "provider",
            "graph_id": self.graph_id,
            "graph_version": self.graph_version,
            "request_digest": grant.get("request_digest").cloned().unwrap_or(Value::Null),
            "execution_route": route,
            "run_id": self.run_id,
            "node_id": node_id,
            "invocation_ref": format!("{}:{}", node_id, attempt),
            "requested_effort": requested_effort,
        });
        let reply =
            tokio::task::spawn_blocking(move || crate::server::call_host_admission_owner(&request))
                .await
                .map_err(|_| AgentGraphError::PayloadError("HOST_OWNER_UNAVAILABLE".into()))?
                .map_err(|code| AgentGraphError::PayloadError(code.into()))?;
        if reply.get("ok").and_then(Value::as_bool) != Some(true) {
            return Err(AgentGraphError::PayloadError("HOST_OWNER_DENIED".into()));
        }
        Ok(())
    }
}

fn ensure_recordable(recorder: &StepRecorder) -> Result<()> {
    if recorder.may_continue() {
        Ok(())
    } else {
        Err(AgentGraphError::PayloadError(
            "CHECKPOINT_PERSISTENCE_FAILURE".into(),
        ))
    }
}

async fn cancellation_requested(
    cancelled: Arc<AtomicBool>,
    cancellation: Arc<Notify>,
) -> Result<()> {
    if cancelled.load(Ordering::SeqCst) {
        return Err(AgentGraphError::Cancelled);
    }
    let notified = cancellation.notified();
    tokio::pin!(notified);
    notified.as_mut().enable();
    // Register before rechecking the atomic flag so a notify_waiters() that
    // races between the first load and waiting cannot be lost.
    if cancelled.load(Ordering::SeqCst) {
        return Err(AgentGraphError::Cancelled);
    }
    notified.await;
    Err(AgentGraphError::Cancelled)
}

pub struct PassthroughNode {
    pub ctx: RunContext,
}
#[async_trait]
impl Node for PassthroughNode {
    async fn execute(&self, _: &AgentState, _: &GraphConfig) -> Result<NodeOutput> {
        self.ctx.check()?;
        Ok(NodeOutput::Done)
    }
}

pub struct LlmNode {
    pub id: String,
    pub base_url: String,
    pub default_model: String,
    /// Provider API key for http(s) llm-pipeline calls (Bearer header).
    pub api_key: Option<String>,
    pub prompt: String,
    pub model: Option<String>,
    pub json_mode: bool,
    pub evidence_required: bool,
    pub max_tokens: Option<usize>,
    pub timeout_ms: u64,
    /// Optional per-node Codex effort. `None` inherits the daemon process policy.
    pub reasoning_effort: Option<String>,
    pub input_key: String,
    pub output_key: String,
    /// Optional file path to prepend to the prompt for project-specific context.
    /// Supports "AGENTS.md" shorthand (resolved from daemon working directory)
    /// and absolute/relative paths. Content is read once before template expansion.
    pub context_file: Option<String>,
    /// Tool definitions exposed to this LLM node during execution.
    /// Each entry is a JSON tool definition in OpenAI function-calling format.
    /// When non-empty, the provider receives tool definitions and may return
    /// tool_calls in the response. The node loops until a text response is
    /// received or max_tool_calls (default 5) is reached.
    pub tools: Vec<serde_json::Value>,
    pub ctx: RunContext,
}

#[async_trait]
impl Node for LlmNode {
    async fn execute(&self, state: &AgentState, _: &GraphConfig) -> Result<NodeOutput> {
        self.ctx.check()?;
        let input = state
            .get_opt::<Value>(&self.input_key)
            .await?
            .unwrap_or(Value::Null);
        let input_json = serde_json::to_string(&input)?;
        // Prepend context file content if configured. This allows graph specs
        // to reference AGENTS.md or project files instead of embedding massive
        // context in every prompt. Large files (>32KB) are truncated.
        let rendered = prompt_with_context(self.context_file.as_deref(), &self.prompt);
        // Expand the input placeholder. Council specs reference the input key
        // by name (e.g. {brief}, {plan}, {input}) — the daemon previously only
        // expanded {input}, so prompts using {<input_key>} sent the literal
        // placeholder to the model and analysts never received the coordinator
        // output (observed 2026-08-03: analysts returned empty content).
        let state_snapshot = state.snapshot().await;
        let rendered = expand_prompt(rendered, &self.input_key, &input_json, &state_snapshot.data);
        let model = self.model.as_deref().unwrap_or(&self.default_model);
        // Reserve the provider attempt before any invocation; the limit cannot
        // be bypassed by parallel nodes and failed calls still count.
        let attempt = self.ctx.reserve_llm_attempt()?;
        // Every provider attempt requires a fresh SessionDB owner claim. Tool
        // loops and nested subgraphs are refused in managed mode until every
        // internal provider send has a corresponding claim boundary.
        let inherited_effort;
        let effective_effort = if let Some(effort) = self.reasoning_effort.as_deref() {
            effort
        } else {
            inherited_effort = std::env::var("AGENT_GRAPH_CODEX_REASONING_EFFORT")
                .unwrap_or_else(|_| "high".to_owned());
            inherited_effort.as_str()
        };
        self.ctx
            .authorize_host_provider(&self.id, attempt, model, effective_effort)
            .await?;
        // Check for a local model executor before falling through to the
        // default provider path. Lease material never enters the prompt,
        // graph state, or provider body — only the lease digest is safe
        // for receipts.
        let _executor_handle = self.ctx.executor.try_acquire(&self.id, &self.id, attempt);
        // When a backend is acquired, the provider path below is skipped
        // and the local executor handles the invocation. The handle is
        // released on drop or after the provider call completes.
        // Currently always None — the default path is unchanged.
        let mut config = LlmConfig::default().with_json_mode(self.json_mode);
        if let Some(tokens) = self.max_tokens {
            config = config.with_max_tokens(tokens as u32);
        }
        // Pass tool definitions to the provider when tools are configured.
        let has_tools = !self.tools.is_empty();
        let mut last_usage: Option<Value> = None;
        let result: std::result::Result<Value, AgentGraphError> = if has_tools {
            let tool_ctx =
                ToolExecContext::new(&self.tools).map_err(AgentGraphError::PayloadError)?;
            let runner = tool_ctx.runner();
            let mut request = llm_pipeline::ToolLoopRequest::new(model, rendered.clone());
            request.config = config;
            request.max_round_trips = 5;
            request.api_key = self.api_key.clone();
            let exec_ctx = ExecCtx::builder(&self.base_url).build();
            let use_openai =
                self.base_url.starts_with("http://") || self.base_url.starts_with("https://");
            let timeout = std::time::Duration::from_millis(self.timeout_ms);
            let mut task = tokio::task::spawn_blocking(move || {
                tokio::runtime::Handle::current().block_on(async move {
                    if use_openai {
                        runner.run_openai_responses(&exec_ctx, request).await
                    } else {
                        runner.run_ollama(&exec_ctx, request).await
                    }
                })
            });
            let response = tokio::select! {
                result = &mut task => {
                    result
                        .map_err(|e| AgentGraphError::PayloadError(format!("tool loop task failed: {e}")))?
                        .map(|r| Value::String(r.final_text))
                        .map_err(|e| AgentGraphError::PayloadError(e.to_string()))
                }
                _ = tokio::time::sleep(timeout) => {
                    task.abort();
                    Err(AgentGraphError::PayloadError(format!(
                        "tool loop timed out after {} ms",
                        self.timeout_ms
                    )))
                }
                _ = cancellation_requested(self.ctx.cancelled.clone(), self.ctx.cancellation.clone()) => {
                    task.abort();
                    Err(AgentGraphError::Cancelled)
                }
            };
            response
        } else if self.base_url == "codex-app-server://" {
            let model = model.to_owned();
            let prompt = rendered.clone();
            let timeout = std::time::Duration::from_millis(self.timeout_ms);
            let reasoning_effort = self.reasoning_effort.clone();
            // Warm workers may be reused only within the same owner grant
            // until a separate host-issued pool lease exists.
            let authorization_scope = self
                .ctx
                .host_grant
                .as_ref()
                .and_then(|grant| grant.get("reference"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let cwd = std::env::current_dir().map_err(|e| {
                AgentGraphError::PayloadError(format!("codex working directory unavailable: {e}"))
            })?;
            tokio::select! {
                result = tokio::task::spawn_blocking(move || {
                    if crate::codex_app_server::use_persistent_worker() {
                        crate::codex_app_server::run_turn_pooled(
                            "codex", &model, &cwd, &prompt, timeout, reasoning_effort.as_deref(), authorization_scope.as_deref(),
                        )
                    } else {
                        crate::codex_app_server::run_turn(
                            "codex", &model, &cwd, &prompt, timeout, reasoning_effort.as_deref(), authorization_scope.as_deref(),
                        )
                    }
                }) => {
                    let text = result
                        .map_err(|e| AgentGraphError::PayloadError(format!("codex app-server task failed: {e}")))?
                        .map_err(AgentGraphError::PayloadError)?;
                    Ok(Value::String(text))
                }
                _ = cancellation_requested(self.ctx.cancelled.clone(), self.ctx.cancellation.clone()) => {
                    Err(AgentGraphError::Cancelled)
                }
            }
        } else {
            let call = LlmCall::new(&self.id, rendered)
                .with_model(model)
                .with_timeout(std::time::Duration::from_millis(self.timeout_ms))
                .with_config(config);
            let mut exec_builder = ExecCtx::builder(&self.base_url);
            // Remote OpenAI-compatible endpoints (http/https) must use the
            // OpenAI backend (/v1/chat/completions). Without this, the
            // llm-pipeline default is OllamaBackend, which sends an Ollama
            // body to /api/generate and is rejected by OpenAI-compatible
            // providers (observed 2026-08-03: maas returned HTTP 400 "Role
            // must be in [user, assistant, ...]"). codex-app-server:// is
            // handled in the branch above; local Ollama keeps the default.
            if self.base_url.starts_with("http://") || self.base_url.starts_with("https://") {
                exec_builder = match self.api_key.as_deref() {
                    Some(key) => exec_builder.openai_with_key(key),
                    None => exec_builder.openai(),
                };
            }
            if let Some(key) = self.api_key.as_deref() {
                // Attach the provider key as a Bearer header on the http(s)
                // llm-pipeline path only. The key is never logged or echoed.
                let mut headers = reqwest::header::HeaderMap::new();
                let value = reqwest::header::HeaderValue::from_str(&format!("Bearer {key}"))
                    .map_err(|e| {
                        AgentGraphError::PayloadError(format!("invalid api key header: {e}"))
                    })?;
                headers.insert(reqwest::header::AUTHORIZATION, value);
                let client = reqwest::Client::builder()
                    .default_headers(headers)
                    .build()
                    .map_err(|e| {
                        AgentGraphError::PayloadError(format!("http client build failed: {e}"))
                    })?;
                exec_builder = exec_builder.client(client);
            }
            let exec_ctx = exec_builder.build();
            tokio::select! {
                result = call.invoke(&exec_ctx, input) => result
                    .map_err(|e| AgentGraphError::PayloadError(e.to_string()))
                    .map(|mut payload| {
                        // Record provider token usage for cost accounting.
                        last_usage = payload.token_usage.as_ref().map(|u| {
                            serde_json::json!({
                                "prompt_tokens": u.prompt_tokens,
                                "completion_tokens": u.completion_tokens,
                                "total_tokens": u.total_tokens,
                            })
                        });
                        // Qwen models on Ollama output to the `reasoning`
                        // field (thinking mode) with empty `content`. When
                        // content is empty and reasoning is populated, use
                        // reasoning as the content so graph nodes receive
                        // usable output.
                        if let Some(content) = payload.value.get("content") {
                            if content.as_str().is_some_and(str::is_empty) {
                                if let Some(reasoning) = payload.value.get("reasoning") {
                                    if reasoning.as_str().is_some_and(|s| !s.is_empty()) {
                                        payload.value["content"] = reasoning.clone();
                                    }
                                }
                            }
                        }
                        payload.value
                    }),
                _ = cancellation_requested(self.ctx.cancelled.clone(), self.ctx.cancellation.clone()) => {
                    Err(AgentGraphError::Cancelled)
                }
            }
        };
        let output = match result {
            Ok(output) => {
                if let Err(error) = validate_usable_provider_output(&output) {
                    self.record_invocation(attempt, model, "failed", last_usage);
                    return Err(error);
                }
                self.record_invocation(attempt, model, "succeeded", last_usage);
                output
            }
            Err(error) => {
                self.record_invocation(attempt, model, "failed", last_usage);
                return Err(error);
            }
        };
        self.ctx.check()?;
        if self.evidence_required {
            validate_research_evidence(&output).map_err(AgentGraphError::PayloadError)?;
        }
        // A node may write only its declared output key. `__input__` is reserved
        // for ingress and explicit legacy/router nodes; mirroring every LLM
        // result there made parallel branches race for the graph's final state.
        state.set_raw(&self.output_key, output).await?;
        Ok(NodeOutput::Done)
    }
}

fn prompt_with_context(context_file: Option<&str>, prompt: &str) -> String {
    let Some(context_file) = context_file else {
        return prompt.to_owned();
    };
    let resolved = match context_file {
        "AGENTS.md" => std::env::current_dir()
            .unwrap_or_default()
            .join("AGENTS.md"),
        path if path.starts_with('/') => std::path::PathBuf::from(path),
        path => std::env::current_dir().unwrap_or_default().join(path),
    };
    match std::fs::read_to_string(resolved) {
        Ok(file_content) => {
            let truncated: String = file_content.chars().take(32768).collect();
            format!("[CONTEXT FILE: {context_file}]\n\n{truncated}\n\n---\n\n{prompt}")
        }
        Err(_) => prompt.to_owned(),
    }
}

fn expand_prompt(
    mut rendered: String,
    input_key: &str,
    input_json: &str,
    state: &std::collections::HashMap<String, Value>,
) -> String {
    rendered = rendered.replace("{input}", input_json);
    if !input_key.is_empty() {
        rendered = rendered.replace(&format!("{{{input_key}}}"), input_json);
    }
    for (key, value) in state {
        if key.starts_with("__") {
            continue;
        }
        let placeholder = format!("{{{key}}}");
        if rendered.contains(&placeholder) {
            if let Ok(json_str) = serde_json::to_string(value) {
                rendered = rendered.replace(&placeholder, &json_str);
            }
        }
    }
    rendered
}

fn validate_usable_provider_output(value: &Value) -> Result<()> {
    let usable = match value {
        Value::Null => false,
        Value::String(text) => !text.trim().is_empty(),
        Value::Array(values) => !values.is_empty(),
        Value::Object(object) => match object.get("content") {
            Some(Value::String(text)) => !text.trim().is_empty(),
            Some(_) => false,
            None => !object.is_empty(),
        },
        Value::Bool(_) | Value::Number(_) => true,
    };
    if usable {
        Ok(())
    } else {
        Err(AgentGraphError::PayloadError(
            "provider returned no usable assistant result".into(),
        ))
    }
}

impl LlmNode {
    /// Append one typed invocation record for the terminal receipt. The record
    /// is derived from the observed attempt, never from graph metadata alone.
    /// `usage` is provider token accounting (prompt/completion/total); None
    /// until llm-pipeline carries it in PayloadOutput. See TOKEN_ACCOUNTING_SPEC.md.
    fn record_invocation(&self, attempt: u64, model: &str, outcome: &str, usage: Option<Value>) {
        if let Ok(mut invocations) = self.ctx.llm_invocations.lock() {
            let mut entry = serde_json::json!({
                "attempt": attempt,
                "node_id": self.id,
                "configured_model": model,
                "outcome": outcome,
            });
            if let Some(u) = usage {
                entry["usage"] = u;
            }
            invocations.push(entry);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        cancellation_requested, expand_prompt, parse_receipt_ledger, prompt_with_context,
        validate_usable_provider_output,
    };
    use serde_json::json;
    use std::sync::{atomic::AtomicBool, Arc};
    use tokio::sync::Notify;

    fn budget_test_context() -> super::RunContext {
        super::RunContext {
            cancelled: Arc::new(AtomicBool::new(false)),
            cancellation: Arc::new(Notify::new()),
            host_grant: None,
            run_id: "fixture-run".into(),
            graph_id: "fixture-graph".into(),
            graph_version: "fixture-version".into(),
            llm_calls: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            max_llm_calls: None,
            node_calls: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            max_nodes: None,
            recorder: None,
            executor: crate::model_executor::ExecutorHandle::none(),
            llm_invocations: Arc::new(std::sync::Mutex::new(Vec::new())),
            subgraph: None,
            subgraph_depth: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            subgraph_limit: 4,
        }
    }

    #[test]
    fn synchronized_contenders_cannot_both_reserve_last_slot() {
        let counter = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let threads: Vec<_> = (0..2)
            .map(|_| {
                let counter = counter.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let first = std::cell::Cell::new(true);
                    super::reserve_counter_with_hook(&counter, Some(1), "BUDGET_EXHAUSTED", || {
                        if first.replace(false) {
                            barrier.wait();
                        }
                    })
                    .is_ok()
                })
            })
            .collect();
        let accepted = threads
            .into_iter()
            .map(|thread| thread.join().expect("worker"))
            .filter(|accepted| *accepted)
            .count();
        assert_eq!(accepted, 1);
        assert_eq!(counter.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn budget_counters_refuse_overflow_without_panic_or_wraparound() {
        use std::sync::atomic::Ordering;
        let ctx = budget_test_context();
        ctx.llm_calls.store(u64::MAX, Ordering::SeqCst);
        ctx.node_calls.store(u64::MAX, Ordering::SeqCst);
        assert!(ctx.reserve_llm_attempt().is_err());
        assert!(ctx.reserve_node().is_err());
        assert_eq!(ctx.llm_calls.load(Ordering::SeqCst), u64::MAX);
        assert_eq!(ctx.node_calls.load(Ordering::SeqCst), u64::MAX);
    }

    #[test]
    fn budget_reservations_never_exceed_cap_under_contention() {
        let mut ctx = budget_test_context();
        ctx.max_llm_calls = Some(7);
        let workers: Vec<_> = (0..16)
            .map(|_| {
                let ctx = ctx.clone();
                std::thread::spawn(move || ctx.reserve_llm_attempt().is_ok())
            })
            .collect();
        let admitted = workers
            .into_iter()
            .map(|w| w.join().expect("worker did not panic"))
            .filter(|ok| *ok)
            .count();
        assert_eq!(admitted, 7);
        assert_eq!(ctx.llm_calls.load(std::sync::atomic::Ordering::SeqCst), 7);
    }

    #[tokio::test]
    async fn cancellation_primitive_wakes_a_pending_wait() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancellation = Arc::new(Notify::new());
        let waiter = tokio::spawn(cancellation_requested(cancelled, cancellation.clone()));
        tokio::task::yield_now().await;
        cancellation.notify_waiters();
        assert!(waiter
            .await
            .expect("cancellation waiter completed")
            .is_err());
    }

    #[test]
    fn context_file_survives_prompt_expansion() {
        let path = std::env::temp_dir().join(format!(
            "agent-graph-context-{}-{}.md",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        std::fs::write(&path, "SOURCE_SENTINEL").expect("context file");
        let rendered =
            prompt_with_context(Some(path.to_str().expect("utf8 path")), "input={input}");
        let expanded = expand_prompt(
            rendered,
            "input",
            "\"PAYLOAD_SENTINEL\"",
            &std::collections::HashMap::new(),
        );
        std::fs::remove_file(path).expect("remove context file");
        assert!(expanded.contains("SOURCE_SENTINEL"));
        assert!(expanded.contains("PAYLOAD_SENTINEL"));
    }

    #[test]
    fn empty_provider_results_are_typed_failures() {
        for value in [
            json!(null),
            json!(""),
            json!({}),
            json!([]),
            json!({"content": ""}),
        ] {
            let error = validate_usable_provider_output(&value).expect_err("empty result rejected");
            assert!(error.to_string().contains("no usable assistant result"));
        }
        assert!(validate_usable_provider_output(&json!("usable")).is_ok());
        assert!(validate_usable_provider_output(&json!({"finding": "usable"})).is_ok());
    }

    #[test]
    fn malformed_receipt_ledger_is_rejected_without_partial_evidence() {
        let error = parse_receipt_ledger("{\"receipt\":1}\nnot-json\n")
            .expect_err("malformed ledger must fail closed");
        assert!(error
            .to_string()
            .contains("WITNESS_LEDGER_PARSE_FAILURE line 2"));
        assert_eq!(
            parse_receipt_ledger("\n{\"receipt\":1}\n").expect("valid ledger"),
            json!([{"receipt":1}])
        );
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct TransformConfig {
    pub operations: Vec<TransformOp>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TransformOp {
    pub op: String,
    pub path: String,
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub value: Value,
    #[serde(default)]
    pub values: Vec<String>,
    #[serde(default)]
    pub template: Option<String>,
}

pub struct TransformNode {
    pub config: TransformConfig,
    pub ctx: RunContext,
}

#[async_trait]
impl Node for TransformNode {
    async fn execute(&self, state: &AgentState, _: &GraphConfig) -> Result<NodeOutput> {
        self.ctx.check()?;
        for op in &self.config.operations {
            apply_transform(state, op).await?;
        }
        Ok(NodeOutput::Done)
    }
}

async fn apply_transform(state: &AgentState, op: &TransformOp) -> Result<()> {
    let current = state
        .get_opt::<Value>(&op.path)
        .await?
        .unwrap_or(Value::Null);
    match op.op.as_str() {
        "set" => state.set_raw(&op.path, op.value.clone()).await?,
        "copy" => {
            let from = op
                .from
                .as_deref()
                .ok_or_else(|| AgentGraphError::StateError("copy requires from".into()))?;
            let v = state.get_opt::<Value>(from).await?.unwrap_or(Value::Null);
            state.set_raw(&op.path, v).await?;
        }
        "delete" => {
            state.remove(&op.path).await;
        }
        "increment" => {
            let a = current.as_f64().unwrap_or(0.0);
            let b = op.value.as_f64().unwrap_or(1.0);
            state.set_raw(&op.path, serde_json::json!(a + b)).await?;
        }
        "append" => {
            let mut out = match current {
                Value::Array(v) => v,
                Value::Null => vec![],
                v => vec![v],
            };
            out.push(op.value.clone());
            state.set_raw(&op.path, Value::Array(out)).await?;
        }
        "merge" | "merge_object" => {
            let mut out = current.as_object().cloned().unwrap_or_default();
            let add = op
                .value
                .as_object()
                .ok_or_else(|| AgentGraphError::StateError("merge value must be object".into()))?;
            out.extend(add.clone());
            state.set_raw(&op.path, Value::Object(out)).await?;
        }
        "select" => {
            let mut out = Map::new();
            for key in &op.values {
                if let Some(v) = state.get_opt::<Value>(key).await? {
                    out.insert(key.clone(), v);
                }
            }
            state.set_raw(&op.path, Value::Object(out)).await?;
        }
        "compare" => {
            state
                .set_raw(&op.path, Value::Bool(current == op.value))
                .await?
        }
        "format" => {
            let mut text = op.template.clone().unwrap_or_default();
            for key in &op.values {
                let v = state.get_opt::<Value>(key).await?.unwrap_or(Value::Null);
                text = text.replace(&format!("{{{key}}}"), value_text(&v).as_str());
            }
            state.set_raw(&op.path, Value::String(text)).await?;
        }
        other => {
            return Err(AgentGraphError::StateError(format!(
                "unsupported transform operation '{other}'"
            )))
        }
    }
    Ok(())
}

fn value_text(value: &Value) -> String {
    value
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| value.to_string())
}

#[derive(Debug, Clone, Deserialize)]
pub struct RouterConfig {
    pub rules: Vec<Rule>,
    pub default: Vec<String>,
}
#[derive(Debug, Clone, Deserialize)]
pub struct Rule {
    pub path: String,
    pub op: String,
    #[serde(default)]
    pub value: Value,
    pub targets: Vec<String>,
}

pub struct RouterNode {
    pub config: RouterConfig,
    pub ctx: RunContext,
}

#[async_trait]
impl Node for RouterNode {
    async fn execute(&self, state: &AgentState, _: &GraphConfig) -> Result<NodeOutput> {
        self.ctx.check()?;
        let mut targets = None;
        for rule in &self.config.rules {
            if predicate(state, rule).await? {
                targets = Some(rule.targets.clone());
                break;
            }
        }
        let targets = targets.unwrap_or_else(|| self.config.default.clone());
        let goto = if targets.is_empty() || targets == ["END"] {
            Navigation::End
        } else if targets.len() == 1 {
            Navigation::Node(targets[0].clone())
        } else {
            Navigation::Nodes(targets)
        };
        let mut update = HashMap::new();
        update.insert(
            "__route__".into(),
            serde_json::to_value(goto_label(&goto)).unwrap_or(Value::Null),
        );
        Ok(NodeOutput::Command(Command {
            update: Some(update),
            goto,
        }))
    }
}

fn goto_label(goto: &Navigation) -> Value {
    match goto {
        Navigation::End => Value::String("END".into()),
        Navigation::Node(v) => Value::String(v.clone()),
        Navigation::Nodes(v) => serde_json::json!(v),
        _ => Value::Null,
    }
}

async fn predicate(state: &AgentState, rule: &Rule) -> Result<bool> {
    let value = state
        .get_opt::<Value>(&rule.path)
        .await?
        .unwrap_or(Value::Null);
    Ok(match rule.op.as_str() {
        "equals" | "eq" => value == rule.value,
        "exists" => !value.is_null(),
        "contains" => value_text(&value).contains(&value_text(&rule.value)),
        "lt" => value
            .as_f64()
            .zip(rule.value.as_f64())
            .is_some_and(|(a, b)| a < b),
        "lte" => value
            .as_f64()
            .zip(rule.value.as_f64())
            .is_some_and(|(a, b)| a <= b),
        "gt" => value
            .as_f64()
            .zip(rule.value.as_f64())
            .is_some_and(|(a, b)| a > b),
        "gte" => value
            .as_f64()
            .zip(rule.value.as_f64())
            .is_some_and(|(a, b)| a >= b),
        "regex" => rule
            .value
            .as_str()
            .and_then(|pat| regex::Regex::new(pat).ok())
            .is_some_and(|re| re.is_match(&value_text(&value))),
        _ => false,
    })
}

pub fn legacy_router(routes: &std::collections::BTreeMap<String, String>) -> RouterConfig {
    RouterConfig {
        rules: routes
            .iter()
            .map(|(pattern, target)| Rule {
                path: "__input__".into(),
                op: "contains".into(),
                value: Value::String(pattern.clone()),
                targets: vec![target.clone()],
            })
            .collect(),
        default: vec!["END".into()],
    }
}

// ── HumanApprovalNode ──────────────────────────────────────────────────

/// A node that signals an approval gate: writes the approval request to state
/// and returns an error that the caller can handle.
pub struct HumanApprovalNode {
    pub prompt_key: String,
    pub output_key: String,
    pub audience: Vec<String>,
    pub allowed_decisions: Vec<String>,
    pub expiry_ms: u64,
    pub ctx: RunContext,
}

#[async_trait]
impl Node for HumanApprovalNode {
    async fn execute(&self, state: &AgentState, _: &GraphConfig) -> Result<NodeOutput> {
        self.ctx.check()?;
        let prompt = state
            .get_opt::<Value>(&self.prompt_key)
            .await?
            .unwrap_or(Value::Null);

        let approval_request = serde_json::json!({
            "prompt": prompt,
            "audience": self.audience,
            "allowed_decisions": self.allowed_decisions,
            "expiry_ms": self.expiry_ms,
            "issued_at": chrono::Utc::now().to_rfc3339(),
            "status": "pending"
        });
        state
            .set_raw("__approval_request__", approval_request)
            .await?;

        // Check if a prior decision was already injected (e.g., via resume)
        if let Some(decision) = state.get_opt::<Value>(&self.output_key).await? {
            if !decision.is_null() {
                return Ok(NodeOutput::Done);
            }
        }

        // Signal interrupt by returning a recognizable error.
        // The graph engine's execute_with_interrupt will catch this.
        Err(AgentGraphError::InterruptError {
            node: "human_approval".into(),
            value: Some(
                serde_json::json!({"approval_required": true, "prompt_key": self.prompt_key}),
            ),
        })
    }
}

// ── ToolNode ───────────────────────────────────────────────────────────

/// A graph node that spawns the Hermes tools MCP broker as a child process
/// and invokes tools through MCP JSON-RPC over stdio.
pub struct ToolNode {
    pub id: String,
    pub python: String,
    pub hermes_source: String,
    pub lease: Value,
    pub receipt_dir: String,
    pub timeout_ms: u64,
    pub ctx: RunContext,
}

fn parse_receipt_ledger(contents: &str) -> Result<Value> {
    let mut receipts = Vec::new();
    for (line_number, line) in contents.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let receipt: Value = serde_json::from_str(line).map_err(|error| {
            AgentGraphError::PayloadError(format!(
                "WITNESS_LEDGER_PARSE_FAILURE line {}: {error}",
                line_number + 1
            ))
        })?;
        receipts.push(receipt);
    }
    Ok(Value::Array(receipts))
}

async fn run_tool_broker(
    python: &str,
    hermes_source: &str,
    lease_path: &str,
    receipt_dir: &str,
    tool_name: &str,
    tool_args: &Value,
) -> Result<(String, ExitStatus, String)> {
    let mut child = TokioCommand::new(python)
        .args(["-m", "agent.transports.hermes_tools_mcp_server"])
        .env("AGENT_GRAPH_LINEAGE", "1")
        .env("AGENT_GRAPH_LINEAGE_LEASE_PATH", lease_path)
        .env("AGENT_GRAPH_LINEAGE_RECEIPT_DIR", receipt_dir)
        .env("PYTHONPATH", hermes_source)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| AgentGraphError::PayloadError(format!("broker spawn: {e}")))?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| AgentGraphError::PayloadError("no stdin".into()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| AgentGraphError::PayloadError("no stdout".into()))?;
    let stderr = child.stderr.take();

    // MCP initialize handshake.
    let init_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "agent-graph-tool-node", "version": "0.1"}
        }
    });
    let init_line = serde_json::to_string(&init_req)
        .map_err(|e| AgentGraphError::PayloadError(format!("init: {e}")))?;
    stdin
        .write_all(format!("{init_line}\n").as_bytes())
        .await
        .map_err(|e| AgentGraphError::PayloadError(format!("write init: {e}")))?;
    stdin
        .flush()
        .await
        .map_err(|e| AgentGraphError::PayloadError(format!("flush init: {e}")))?;

    let mut reader = BufReader::new(stdout);
    let mut response = String::new();
    reader
        .read_line(&mut response)
        .await
        .map_err(|e| AgentGraphError::PayloadError(format!("read init: {e}")))?;

    // Send initialized notification.
    let notified = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    });
    let notified_line = serde_json::to_string(&notified)
        .map_err(|e| AgentGraphError::PayloadError(format!("notify: {e}")))?;
    stdin
        .write_all(format!("{notified_line}\n").as_bytes())
        .await
        .map_err(|e| AgentGraphError::PayloadError(format!("write notify: {e}")))?;
    stdin
        .flush()
        .await
        .map_err(|e| AgentGraphError::PayloadError(format!("flush notify: {e}")))?;

    // Make the tool call.
    let call_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": tool_name,
            "arguments": tool_args
        }
    });
    let call_line = serde_json::to_string(&call_req)
        .map_err(|e| AgentGraphError::PayloadError(format!("call: {e}")))?;
    stdin
        .write_all(format!("{call_line}\n").as_bytes())
        .await
        .map_err(|e| AgentGraphError::PayloadError(format!("write call: {e}")))?;
    stdin
        .flush()
        .await
        .map_err(|e| AgentGraphError::PayloadError(format!("flush call: {e}")))?;

    response.clear();
    reader
        .read_line(&mut response)
        .await
        .map_err(|e| AgentGraphError::PayloadError(format!("read result: {e}")))?;

    // Drop stdin to signal EOF, then wait for the broker under the same
    // caller-owned deadline as spawn, handshake, writes, and response reads.
    drop(stdin);
    let status = child
        .wait()
        .await
        .map_err(|e| AgentGraphError::PayloadError(format!("wait: {e}")))?;

    // Capture stderr for diagnostics, preserving the first-line behavior.
    let stderr_output = if let Some(stderr) = stderr {
        let mut buf = String::new();
        let _ = BufReader::new(stderr).read_line(&mut buf).await;
        buf
    } else {
        String::new()
    };

    Ok((response, status, stderr_output))
}

#[async_trait]
impl Node for ToolNode {
    async fn execute(&self, state: &AgentState, _: &GraphConfig) -> Result<NodeOutput> {
        self.ctx.check()?;

        // Write lease to a temp file the broker can read.
        let lease_path = format!("{}/lease.json", self.receipt_dir);
        std::fs::create_dir_all(&self.receipt_dir)
            .map_err(|e| AgentGraphError::PayloadError(format!("receipt dir: {e}")))?;
        std::fs::write(
            &lease_path,
            serde_json::to_string(&self.lease)
                .map_err(|e| AgentGraphError::PayloadError(format!("lease serialize: {e}")))?,
        )
        .map_err(|e| AgentGraphError::PayloadError(format!("lease write: {e}")))?;

        // Build the read-only tool call from graph state.
        let tool_name = state
            .get_opt::<Value>("__tool_name__")
            .await?
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| "read_file".to_owned());
        let tool_args: Value = state
            .get_opt::<Value>("__tool_args__")
            .await?
            .unwrap_or(Value::Null);

        // One deadline covers broker spawn, MCP handshake, tool dispatch,
        // response capture, process exit, and diagnostic stderr collection.
        let timeout_dur = std::time::Duration::from_millis(self.timeout_ms);
        let broker_result = tokio::select! {
            biased;
            _ = cancellation_requested(self.ctx.cancelled.clone(), self.ctx.cancellation.clone()) => {
                return Err(AgentGraphError::Cancelled);
            }
            result = tokio::time::timeout(
                timeout_dur,
                run_tool_broker(
                    &self.python,
                    &self.hermes_source,
                    &lease_path,
                    &self.receipt_dir,
                    &tool_name,
                    &tool_args,
                ),
            ) => {
                result.map_err(|_| AgentGraphError::PayloadError("broker timed out".into()))?
            }
        };
        let (response, status, stderr_output) = broker_result?;
        self.ctx.check()?;

        // Parse MCP response.
        let result: Value = serde_json::from_str(&response).map_err(|e| {
            AgentGraphError::PayloadError(format!(
                "parse result (exit={status:?}, stderr={stderr_output:?}): {e}"
            ))
        })?;

        let tool_output = result
            .get("result")
            .and_then(|r| r.get("content"))
            .and_then(|c| c.as_array())
            .and_then(|arr| arr.first())
            .and_then(|item| item.get("text"))
            .cloned()
            .unwrap_or(Value::Null);

        // Check for errors.
        if let Some(err) = result.get("error") {
            return Err(AgentGraphError::PayloadError(format!(
                "tool '{tool_name}' failed: {err}"
            )));
        }
        if !status.success() {
            return Err(AgentGraphError::PayloadError(format!(
                "broker exited {status}: {stderr_output}"
            )));
        }

        // Read receipt ledger for verification.
        let ledger_path = format!("{}/ledger.jsonl", self.receipt_dir);
        let receipt_evidence = if let Ok(contents) = std::fs::read_to_string(&ledger_path) {
            parse_receipt_ledger(&contents)?
        } else {
            Value::Null
        };

        self.ctx.check()?;
        state
            .set_raw("__tool_result__", tool_output.clone())
            .await?;
        self.ctx.check()?;
        state.set_raw("__tool_receipts__", receipt_evidence).await?;
        self.ctx.check()?;
        state.set_raw("__tool_success__", Value::Bool(true)).await?;

        Ok(NodeOutput::Done)
    }
}

#[cfg(all(test, unix))]
mod tool_node_lifecycle_tests {
    use super::{RunContext, ToolNode};
    use ri_agent_graph::config::GraphConfig;
    use ri_agent_graph::error::AgentGraphError;
    use ri_agent_graph::node::Node;
    use ri_agent_graph::state::AgentState;
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        Arc, Mutex,
    };
    use std::time::Duration;
    use tokio::sync::Notify;

    fn context() -> RunContext {
        RunContext {
            cancelled: Arc::new(AtomicBool::new(false)),
            cancellation: Arc::new(Notify::new()),
            host_grant: None,
            run_id: "tool-node-test-run".into(),
            graph_id: "tool-node-test-graph".into(),
            graph_version: "test".into(),
            llm_calls: Arc::new(AtomicU64::new(0)),
            max_llm_calls: None,
            node_calls: Arc::new(AtomicU64::new(0)),
            max_nodes: None,
            recorder: None,
            executor: crate::model_executor::ExecutorHandle::none(),
            llm_invocations: Arc::new(Mutex::new(Vec::new())),
            subgraph: None,
            subgraph_depth: Arc::new(AtomicU32::new(0)),
            subgraph_limit: 4,
        }
    }

    fn write_broker(temp: &tempfile::TempDir, body: &str) -> String {
        let path = temp.path().join("broker.sh");
        std::fs::write(&path, format!("#!/bin/sh\nset -eu\n{body}")).expect("write fixture broker");
        let mut permissions = std::fs::metadata(&path)
            .expect("stat fixture broker")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&path, permissions).expect("make fixture broker executable");
        path.to_string_lossy().into_owned()
    }

    fn node(
        temp: &tempfile::TempDir,
        python: String,
        timeout_ms: u64,
        ctx: RunContext,
    ) -> ToolNode {
        ToolNode {
            id: "tool".into(),
            python,
            hermes_source: temp.path().to_string_lossy().into_owned(),
            lease: json!({"fixture": true}),
            receipt_dir: temp.path().to_string_lossy().into_owned(),
            timeout_ms,
            ctx,
        }
    }

    fn assert_broker_timeout(result: Result<ri_agent_graph::command::NodeOutput, AgentGraphError>) {
        assert!(matches!(
            result,
            Err(AgentGraphError::PayloadError(message)) if message == "broker timed out"
        ));
    }

    fn broker_process_stopped(pid: libc::pid_t) -> bool {
        #[cfg(target_os = "linux")]
        {
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                return true;
            };
            matches!(
                stat.rsplit_once(')')
                    .and_then(|(_, remainder)| remainder.split_whitespace().next()),
                Some("Z" | "X")
            )
        }
        #[cfg(not(target_os = "linux"))]
        {
            let result = unsafe { libc::kill(pid, 0) };
            result != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn timeout_covers_initialize_handshake() {
        let temp = tempfile::tempdir().expect("tempdir");
        let python = write_broker(
            &temp,
            r#"
IFS= read -r init
sleep 0.35
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{}}'
IFS= read -r initialized
IFS= read -r call
printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":"ok"}]}}'
"#,
        );
        let state = AgentState::new();
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            node(&temp, python, 80, context()).execute(&state, &GraphConfig::default()),
        )
        .await
        .expect("ToolNode must return within the test bound");

        assert_broker_timeout(result);
        assert_eq!(
            state
                .get_opt::<serde_json::Value>("__tool_success__")
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn timeout_covers_tools_call_response() {
        let temp = tempfile::tempdir().expect("tempdir");
        let python = write_broker(
            &temp,
            r#"
IFS= read -r init
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{}}'
IFS= read -r initialized
IFS= read -r call
sleep 0.35
printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":"ok"}]}}'
"#,
        );
        let state = AgentState::new();
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            node(&temp, python, 80, context()).execute(&state, &GraphConfig::default()),
        )
        .await
        .expect("ToolNode must return within the test bound");

        assert_broker_timeout(result);
        assert_eq!(
            state
                .get_opt::<serde_json::Value>("__tool_success__")
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancellation_during_initialize_kills_broker_and_writes_no_success_state() {
        let temp = tempfile::tempdir().expect("tempdir");
        let python = write_broker(
            &temp,
            r#"
IFS= read -r init
printf '%s\n' "$$" > "$AGENT_GRAPH_LINEAGE_RECEIPT_DIR/pid"
: > "$AGENT_GRAPH_LINEAGE_RECEIPT_DIR/ready"
while [ ! -e "$AGENT_GRAPH_LINEAGE_RECEIPT_DIR/release" ]; do :; done
: > "$AGENT_GRAPH_LINEAGE_RECEIPT_DIR/finished"
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{}}'
IFS= read -r initialized
IFS= read -r call
printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":"ok"}]}}'
"#,
        );
        let state = AgentState::new();
        let ctx = context();
        let cancelled = ctx.cancelled.clone();
        let cancellation = ctx.cancellation.clone();
        let node = node(&temp, python, 2_000, ctx);
        let task_state = state.clone();
        let mut task =
            tokio::spawn(async move { node.execute(&task_state, &GraphConfig::default()).await });

        tokio::time::timeout(Duration::from_secs(2), async {
            while !temp.path().join("ready").exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("fixture broker reached initialize read");

        cancelled.store(true, Ordering::SeqCst);
        cancellation.notify_waiters();
        let prompt_completion = tokio::time::timeout(Duration::from_millis(150), &mut task).await;
        let cancelled_promptly = prompt_completion.is_ok();
        if prompt_completion.is_err() {
            // Release the fixture so a broken implementation cannot strand a
            // child or a blocked test worker after the assertion fails.
            std::fs::write(temp.path().join("release"), "release").expect("release fixture broker");
        }
        let joined = match prompt_completion {
            Ok(joined) => joined,
            Err(_) => tokio::time::timeout(Duration::from_secs(2), &mut task)
                .await
                .expect("fixture broker released"),
        };

        assert!(
            cancelled_promptly,
            "cancellation must terminate the child promptly"
        );
        assert!(matches!(joined, Ok(Err(AgentGraphError::Cancelled))));
        let broker_pid = std::fs::read_to_string(temp.path().join("pid"))
            .expect("fixture records its process id")
            .trim()
            .parse::<libc::pid_t>()
            .expect("fixture pid is valid");
        tokio::time::timeout(Duration::from_secs(1), async {
            while !broker_process_stopped(broker_pid) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("cancellation stops the broker process");
        assert!(!temp.path().join("finished").exists());
        for key in ["__tool_result__", "__tool_receipts__", "__tool_success__"] {
            assert_eq!(
                state.get_opt::<serde_json::Value>(key).await.unwrap(),
                None,
                "{key}"
            );
        }
    }
}

/// Explicit bounded loop: re-enters `entry` until `max_iterations` is reached,
/// then navigates to `exit` (or END). The engine's graph-level max_iterations
/// remains the outer safety net. The loop node always navigates explicitly so
/// multi-out-edge fan-out cannot fire during a cycle.
pub struct LoopNode {
    pub entry: String,
    pub exit: String,
    pub max_iterations: u64,
    pub counter_key: String,
    pub ctx: RunContext,
}

#[async_trait]
impl Node for LoopNode {
    async fn execute(&self, state: &AgentState, _: &GraphConfig) -> Result<NodeOutput> {
        self.ctx.check()?;
        let count: u64 = state.get_opt::<u64>(&self.counter_key).await?.unwrap_or(0);
        let mut update = HashMap::new();
        if count < self.max_iterations {
            update.insert(self.counter_key.clone(), Value::from(count + 1));
            Ok(NodeOutput::Command(Command {
                goto: Navigation::Node(self.entry.clone()),
                update: Some(update),
            }))
        } else {
            update.insert(self.counter_key.clone(), Value::Null);
            let goto = if self.exit == "END" {
                Navigation::End
            } else {
                Navigation::Node(self.exit.clone())
            };
            Ok(NodeOutput::Command(Command {
                goto,
                update: Some(update),
            }))
        }
    }
}

/// Subgraph reference: executes another registered graph through the host-provided
/// runner, then writes the referenced graph's terminal output under `output_key`
/// and returns Done (engine follows this node's out-edges).
pub struct SubgraphNode {
    pub graph_name: String,
    pub input_key: String,
    pub output_key: String,
    pub ctx: RunContext,
}

#[async_trait]
impl Node for SubgraphNode {
    async fn execute(&self, state: &AgentState, _: &GraphConfig) -> Result<NodeOutput> {
        self.ctx.check()?;
        let depth = self.ctx.subgraph_depth.fetch_add(1, Ordering::SeqCst) + 1;
        if depth > self.ctx.subgraph_limit {
            self.ctx.subgraph_depth.fetch_sub(1, Ordering::SeqCst);
            return Err(AgentGraphError::ExecutionError(format!(
                "subgraph depth exceeded (limit {})",
                self.ctx.subgraph_limit
            )));
        }
        let input = state
            .get_opt::<Value>(&self.input_key)
            .await?
            .unwrap_or(Value::Null);
        let runner = self.ctx.subgraph.clone().ok_or_else(|| {
            AgentGraphError::ExecutionError("subgraph executor unavailable".into())
        })?;
        let future = (runner.inner)(self.graph_name.clone(), input, depth);
        let result = future.await;
        self.ctx.subgraph_depth.fetch_sub(1, Ordering::SeqCst);
        let output = result.map_err(AgentGraphError::ExecutionError)?;
        state.set_raw(&self.output_key, output).await?;
        Ok(NodeOutput::Done)
    }
}
