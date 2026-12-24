use aios_kernel::CallContext;
use serde::{Deserialize, Serialize};

use crate::{Cancelled, HookContext, Message, ModelTransportGate, Result, ToolSpec, slot};

slot!(ContextEngine, "context.engine", dyn ContextProjector);

/// The current inference route, as selected by the host's admitted assembly.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ContextModelRoute {
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<String>,
}

/// The committed prefix observed at admission and the host's current turn.
/// A cursor is the next index in the committed prefix within this session epoch.
#[derive(Serialize)]
pub struct ContextInput<'a> {
    pub identity: &'a HookContext,
    pub committed: &'a [Message],
    pub cursor: usize,
    pub current: &'a [Message],
    pub tools: &'a [ToolSpec],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_budget: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_route: Option<ContextModelRoute>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_model_route: Option<&'a ContextModelRoute>,
    pub after_overflow: bool,
    #[serde(skip)]
    pub transport_gate: Option<&'a ModelTransportGate<'a>>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ContextProjection {
    /// Replacement for the committed prefix in this model request only.
    pub previous: Vec<Message>,
    #[serde(default)]
    pub context: Vec<String>,
}

/// An accepted ledger append. The identity stays the same on every delivery attempt.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct AcceptedTurn {
    pub identity: HookContext,
    pub cursor: usize,
    pub messages: Vec<Message>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextReceipt {
    Committed,
    Duplicate,
}

#[derive(Debug)]
pub struct ContextOverflow {
    pub token_budget: u64,
    pub estimated_tokens: u64,
    pub source: ContextOverflowSource,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextOverflowSource {
    InputBudget,
    Provider,
}

impl std::fmt::Display for ContextOverflow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "model context overflow ({} estimated tokens, {} input budget)",
            self.estimated_tokens, self.token_budget
        )
    }
}

impl std::error::Error for ContextOverflow {}

#[derive(Serialize)]
#[serde(rename_all = "snake_case", tag = "reason")]
pub enum CompactionTrigger<'a> {
    Manual {
        instructions: Option<&'a str>,
    },
    Command {
        args: Option<&'a str>,
    },
    Overflow {
        estimated_tokens: u64,
        source: ContextOverflowSource,
    },
}

#[derive(Serialize)]
pub struct CompactionInput<'a> {
    pub identity: &'a HookContext,
    pub committed: &'a [Message],
    pub token_budget: u64,
    #[serde(skip)]
    pub transport_gate: Option<&'a ModelTransportGate<'a>>,
    #[serde(flatten)]
    pub trigger: CompactionTrigger<'a>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CompactionOutcome {
    pub ok: bool,
    pub compacted: bool,
    pub reason: Option<String>,
    pub tokens_before: Option<u64>,
    pub tokens_after: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<CompactionReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_result: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "format", rename_all = "kebab-case", deny_unknown_fields)]
pub enum CompactionReceipt {
    DshSession {
        session_id: String,
        operation_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_command_id: Option<String>,
        start_seq: u64,
        summary_seq: u64,
        end_seq: u64,
        shadowed_seqs: Vec<u64>,
        shadowed_tokens: u64,
    },
}

pub trait ContextProjector: Send + Sync {
    /// A stable consumer identity for one compatible store across worker generations.
    fn consumer(&self) -> Option<&str> {
        None
    }

    /// Reuse the initial projection across the model requests of an admitted turn.
    fn project_once_per_turn(&self) -> bool {
        false
    }

    fn owns_compaction(&self) -> bool {
        false
    }

    fn recovers_context_overflow(&self) -> bool {
        self.owns_compaction()
    }

    fn compact(
        &self,
        _ctx: &CallContext<'_>,
        _input: &CompactionInput<'_>,
        _cancelled: &Cancelled<'_>,
    ) -> Result<CompactionOutcome> {
        Err("context compaction is unsupported by the selected engine".into())
    }

    fn maintains_accepted_turns(&self) -> bool {
        false
    }

    fn project(
        &self,
        ctx: &CallContext<'_>,
        input: &ContextInput<'_>,
        cancelled: &Cancelled<'_>,
    ) -> Result<ContextProjection>;

    /// The implementation must record the append and its identity atomically.
    fn commit(&self, _ctx: &CallContext<'_>, _turn: &AcceptedTurn) -> Result<ContextReceipt> {
        Err("context engine does not support accepted-turn delivery".into())
    }

    fn commit_with_transport_gate(
        &self,
        ctx: &CallContext<'_>,
        turn: &AcceptedTurn,
        _gate: Option<&ModelTransportGate<'_>>,
    ) -> Result<ContextReceipt> {
        self.commit(ctx, turn)
    }

    /// Reconcile the engine's state after a confirmed append. Calls can be retried.
    fn maintain(&self, _ctx: &CallContext<'_>, _turn: &AcceptedTurn) -> Result<()> {
        Err("context engine does not support accepted-turn maintenance".into())
    }

    fn maintain_with_transport_gate(
        &self,
        ctx: &CallContext<'_>,
        turn: &AcceptedTurn,
        _gate: Option<&ModelTransportGate<'_>>,
    ) -> Result<()> {
        self.maintain(ctx, turn)
    }
}
