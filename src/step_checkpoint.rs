//! Durable per-step checkpoints for resuming failed or interrupted runs.
//!
//! One signed row per run holds what is needed to continue it: the state after
//! the last completed step, the nodes that run next, and budget usage. The row
//! is written before the first step, after every step, and on every budget
//! reservation, so calls in flight at a crash are still counted.
//!
//! A step is the unit of resume. A step that did not complete is replayed in
//! full, including parallel branches that had already returned.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use ri_agent_graph::checkpoint::Checkpoint;
use ri_agent_graph::checkpointer::CheckpointSaver;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::run_manager::BudgetCounters;
use crate::spec::{ensure_size, MAX_STATE_BYTES};
use crate::store::PersistentStore;

/// Everything signed for one resumable run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepCheckpoint {
    pub run_id: String,
    pub graph_id: String,
    pub graph_version: String,
    /// Steps finished across this run and every run it was resumed from.
    pub completed_steps: u64,
    /// Nodes of the first unfinished step.
    pub frontier: Vec<String>,
    /// State after the last completed step.
    pub state: Value,
    /// Effective budgets, as accepted at start or resume.
    pub budgets: Value,
    /// Cumulative usage, including attempts that failed or never returned.
    pub counters: BudgetCounters,
    /// Route the original run used, recorded so a resume cannot hide a change.
    pub default_model: String,
    pub provider: String,
}

struct Inner {
    store: PersistentStore,
    checkpoint: Mutex<StepCheckpoint>,
    base_steps: u64,
    base_wall_ms: u64,
    started: Instant,
    /// A checkpoint that is out of date is still on disk.
    stale: AtomicBool,
}

/// Writes the checkpoint of one executing run.
#[derive(Clone)]
pub struct StepRecorder(Arc<Inner>);

impl StepRecorder {
    /// Persist the starting point. Returns `None`, leaving the run
    /// non-resumable, when it cannot be stored.
    pub fn begin(store: PersistentStore, checkpoint: StepCheckpoint) -> Option<Self> {
        let recorder = Self(Arc::new(Inner {
            store,
            base_steps: checkpoint.completed_steps,
            base_wall_ms: checkpoint.counters.wall_clock_ms,
            checkpoint: Mutex::new(checkpoint),
            started: Instant::now(),
            stale: AtomicBool::new(false),
        }));
        recorder.update(|_| {}).then_some(recorder)
    }

    /// False once an out-of-date checkpoint could not be removed. Running
    /// anything further would let a resume repeat it.
    pub fn may_continue(&self) -> bool {
        !self.0.stale.load(Ordering::SeqCst)
    }

    /// Record a budget reservation before the work it pays for starts.
    pub fn note_usage(&self, llm_calls: Option<u64>, nodes: Option<u64>) {
        self.update(|checkpoint| {
            if let Some(used) = llm_calls {
                checkpoint.counters.llm_calls = checkpoint.counters.llm_calls.max(used);
            }
            if let Some(used) = nodes {
                checkpoint.counters.nodes = checkpoint.counters.nodes.max(used);
            }
        });
    }

    /// Apply a change and persist it. A checkpoint that cannot be written is
    /// removed: a stale one would replay steps that already completed.
    fn update(&self, change: impl FnOnce(&mut StepCheckpoint)) -> bool {
        let Ok(mut checkpoint) = self.0.checkpoint.lock() else {
            return false;
        };
        change(&mut checkpoint);
        checkpoint.counters.wall_clock_ms = self
            .0
            .base_wall_ms
            .saturating_add(self.0.started.elapsed().as_millis().min(u64::MAX as u128) as u64);
        let result = ensure_size(&checkpoint.state, MAX_STATE_BYTES, "checkpoint state")
            .and_then(|()| self.0.store.put_step_checkpoint(&checkpoint));
        match result {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(run_id = %checkpoint.run_id, %error, "step checkpoint unavailable");
                if let Err(error) = self.0.store.delete_step_checkpoint(&checkpoint.run_id) {
                    tracing::error!(run_id = %checkpoint.run_id, %error, "stale step checkpoint remains; stopping run");
                    self.0.stale.store(true, Ordering::SeqCst);
                }
                false
            }
        }
    }
}

/// The engine calls this after each completed step, before the next one starts.
#[async_trait]
impl CheckpointSaver for StepRecorder {
    async fn save(&self, step: &Checkpoint) -> ri_agent_graph::Result<()> {
        let mut frontier: Vec<String> = Vec::new();
        for node in &step.active_nodes {
            if node != ri_agent_graph::END && !frontier.contains(node) {
                frontier.push(node.clone());
            }
        }
        let state: Map<String, Value> = step.state.data.clone().into_iter().collect();
        let completed = self
            .0
            .base_steps
            .saturating_add(step.step_number as u64 + 1);
        self.update(|checkpoint| {
            checkpoint.completed_steps = completed;
            checkpoint.frontier = frontier;
            checkpoint.state = Value::Object(state);
        });
        Ok(())
    }

    async fn load(&self, _: &str) -> ri_agent_graph::Result<Option<Checkpoint>> {
        Ok(None)
    }

    async fn load_history(&self, _: &str) -> ri_agent_graph::Result<Vec<Checkpoint>> {
        Ok(Vec::new())
    }

    async fn clear(&self, _: &str) -> ri_agent_graph::Result<()> {
        Ok(())
    }
}

/// Where a resumed execution starts.
pub struct StepResume {
    pub frontier: Vec<String>,
    pub state: HashMap<String, Value>,
    pub completed_steps: u64,
    pub counters: BudgetCounters,
    /// Copied into the terminal receipt.
    pub provenance: Value,
}
