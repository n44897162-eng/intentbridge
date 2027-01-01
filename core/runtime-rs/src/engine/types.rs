//! Public protocol types and internal state-machine enums for the engine.

use crate::conditions::Facts;
use crate::events::RunEvent;
use crate::ir::ValidationLimits;
use ib_anchor::{Candidate, Evidence, RankedCandidate};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

pub const ENGINE_PROTOCOL_VERSION: &str = "1.0.0";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum EngineState {
    Draft,
    Validated,
    Armed,
    Running,
    WaitingCondition,
    PausedForApproval,
    PausedForDisambiguation,
    PausedForOutcome,
    PausedForRecovery,
    Succeeded,
    Failed,
    Cancelled,
    OutcomeUnknown,
}

impl EngineState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Draft => "DRAFT",
            Self::Validated => "VALIDATED",
            Self::Armed => "ARMED",
            Self::Running => "RUNNING",
            Self::WaitingCondition => "WAITING_CONDITION",
            Self::PausedForApproval => "PAUSED_FOR_APPROVAL",
            Self::PausedForDisambiguation => "PAUSED_FOR_DISAMBIGUATION",
            Self::PausedForOutcome => "PAUSED_FOR_OUTCOME",
            Self::PausedForRecovery => "PAUSED_FOR_RECOVERY",
            Self::Succeeded => "SUCCEEDED",
            Self::Failed => "FAILED",
            Self::Cancelled => "CANCELLED",
            Self::OutcomeUnknown => "OUTCOME_UNKNOWN",
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::Cancelled | Self::OutcomeUnknown
        )
    }
}

#[derive(Debug, Clone)]
pub struct BridgeError {
    pub code: String,
    pub message: String,
    pub detail: Option<Value>,
    pub platform_detail: Option<String>,
    pub retryable: Option<bool>,
}

impl BridgeError {
    pub fn new(code: &str, message: &str) -> Self {
        Self {
            code: code.to_string(),
            message: message.to_string(),
            detail: None,
            platform_detail: None,
            retryable: None,
        }
    }

    pub fn with_detail(mut self, detail: Value) -> Self {
        self.detail = Some(detail);
        self
    }

    pub fn retryable(mut self, retryable: bool) -> Self {
        self.retryable = Some(retryable);
        self
    }
}

impl Serialize for BridgeError {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("BridgeError", 5)?;
        state.serialize_field("code", &self.code)?;
        state.serialize_field("message", &self.message)?;
        if let Some(detail) = &self.detail {
            state.serialize_field("detail", detail)?;
        }
        if let Some(platform_detail) = &self.platform_detail {
            state.serialize_field("platform_detail", platform_detail)?;
        }
        if let Some(retryable) = &self.retryable {
            state.serialize_field("retryable", retryable)?;
        }
        state.end()
    }
}

impl<'de> Deserialize<'de> for BridgeError {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            code: String,
            #[serde(default)]
            message: String,
            #[serde(default)]
            detail: Option<Value>,
            #[serde(default)]
            platform_detail: Option<String>,
            #[serde(default)]
            retryable: Option<bool>,
        }
        let raw = Raw::deserialize(deserializer)?;
        Ok(Self {
            code: raw.code,
            message: raw.message,
            detail: raw.detail,
            platform_detail: raw.platform_detail,
            retryable: raw.retryable,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EngineConfig {
    pub max_steps_per_run: usize,
    pub max_runtime_ms: f64,
    pub max_retries: u32,
    pub max_branch_jumps: u32,
    pub default_timeout_ms: f64,
    pub require_approval_for: Vec<String>,
    pub allow_visual_only_auto: bool,
    pub min_auto_score: f64,
    pub ambiguity_margin: f64,
    pub min_semantic_score: f64,
    pub retry_backoff_ms: f64,
    pub retry_max_backoff_ms: f64,
    pub retry_jitter_ratio: f64,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            max_steps_per_run: 100,
            max_runtime_ms: 15.0 * 60.0 * 1000.0,
            max_retries: 2,
            max_branch_jumps: 100,
            default_timeout_ms: 30_000.0,
            require_approval_for: vec!["sensitive".into(), "irreversible".into()],
            allow_visual_only_auto: false,
            min_auto_score: 0.72,
            ambiguity_margin: 0.08,
            min_semantic_score: 0.6,
            retry_backoff_ms: 250.0,
            retry_max_backoff_ms: 4000.0,
            retry_jitter_ratio: 0.2,
        }
    }
}

impl EngineConfig {
    pub(super) fn anchor(&self) -> ib_anchor::AnchorConfig {
        ib_anchor::AnchorConfig {
            min_score: self.min_auto_score,
            ambiguity_margin: self.ambiguity_margin,
            min_semantic_score: self.min_semantic_score,
            min_semantic_for_native_auto: self.min_semantic_score,
            allow_visual_only_auto: self.allow_visual_only_auto,
            strict: false,
        }
    }

    pub(super) fn validation_limits(&self) -> ValidationLimits {
        ValidationLimits {
            max_steps: self.max_steps_per_run,
            max_step_timeout_ms: 120_000,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalSummary {
    pub action: String,
    pub risk: String,
    pub step_name: Option<String>,
    pub target_label: Option<String>,
    pub params_preview: Value,
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TargetPolicy {
    pub mode: String,
    pub min_score: f64,
    pub ambiguity_margin: f64,
    pub visual_only_requires_confirmation: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedTarget {
    pub candidate_id: String,
    pub score: f64,
    pub evidence: Evidence,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind")]
pub enum Directive {
    ResolveTarget {
        step_id: String,
        attempt_id: String,
        target: Value,
        risk: String,
    },
    PerformAction {
        step_id: String,
        attempt_id: String,
        action: String,
        params: Value,
        target: Option<Value>,
        risk: String,
        idempotency_key: Option<String>,
        resolved: Option<ResolvedTarget>,
        params_preview: Value,
    },
    AwaitCondition {
        step_id: String,
        attempt_id: String,
        condition_id: String,
        condition: Value,
        purpose: String,
        deadline_mono_ms: f64,
        poll_after_ms: f64,
    },
    AwaitApproval {
        step_id: String,
        attempt_id: String,
        summary: ApprovalSummary,
    },
    AwaitDisambiguation {
        step_id: String,
        attempt_id: String,
        reason: String,
        candidates: Vec<RankedCandidate>,
        policy: TargetPolicy,
    },
    AwaitOutcomeDecision {
        step_id: String,
        attempt_id: String,
        error: BridgeError,
        last_known_state: String,
    },
    AwaitRecovery {
        step_id: Option<String>,
        reason: String,
        options: Vec<String>,
        error: Option<BridgeError>,
    },
    AwaitTimer {
        step_id: Option<String>,
        wake_at_mono_ms: f64,
        reason: String,
    },
    Finished {
        status: String,
        error: Option<BridgeError>,
    },
}

#[derive(Debug, Clone)]
pub struct StepOutput {
    pub schema_version: String,
    pub state: EngineState,
    pub events: Vec<RunEvent>,
    pub directive: Directive,
}

impl StepOutput {
    pub fn to_value(&self) -> Value {
        let mut map = match serde_json::to_value(&self.directive) {
            Ok(Value::Object(map)) => map,
            _ => Map::new(),
        };
        map.insert("schema_version".into(), json!(self.schema_version));
        map.insert("state".into(), json!(self.state.as_str()));
        map.insert("events".into(), json!(self.events));
        Value::Object(map)
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    Pre,
    Resolve,
    Approval,
    Action,
    Post,
    RetryWait,
    Complete,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Purpose {
    Pre,
    Post,
    Wait,
    Branch,
    Assert,
    ScrollBoundary,
}

impl Purpose {
    pub(super) fn as_str(&self) -> &'static str {
        match self {
            Self::Pre => "precondition",
            Self::Post => "postcondition",
            Self::Wait => "wait",
            Self::Branch => "wait",
            Self::Assert => "postcondition",
            Self::ScrollBoundary => "boundary",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Pending {
    Idle,
    Resolve {
        step_id: String,
        attempt_id: String,
    },
    Action {
        step_id: String,
        attempt_id: String,
    },
    Condition {
        step_id: String,
        condition_id: String,
        purpose: Purpose,
        deadline: f64,
        round: u32,
    },
    Approval {
        step_id: String,
        attempt_id: String,
    },
    Disambiguation {
        step_id: String,
        attempt_id: String,
        ids: Vec<String>,
    },
    Outcome {
        step_id: String,
        attempt_id: String,
    },
    Recovery {
        reason: String,
        options: Vec<String>,
    },
    Timer {
        wake_at: f64,
    },
    Finished,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind")]
pub enum EngineInput {
    Candidates {
        now_mono_ms: f64,
        step_id: String,
        attempt_id: String,
        candidates: Vec<Candidate>,
        facts: Option<Facts>,
    },
    ActionDone {
        now_mono_ms: f64,
        step_id: String,
        attempt_id: String,
        outcome: String,
        error: Option<BridgeError>,
        facts: Option<Facts>,
        text: Option<String>,
    },
    Observation {
        now_mono_ms: f64,
        step_id: String,
        attempt_id: Option<String>,
        condition_id: String,
        facts: Facts,
    },
    Approval {
        now_mono_ms: f64,
        step_id: String,
        attempt_id: String,
        approved: bool,
        approval_id: Option<String>,
    },
    Disambiguation {
        now_mono_ms: f64,
        step_id: String,
        attempt_id: String,
        candidate_id: String,
    },
    OutcomeDecision {
        now_mono_ms: f64,
        step_id: String,
        attempt_id: String,
        decision: String,
    },
    Pause {
        now_mono_ms: f64,
    },
    RecoveryDecision {
        now_mono_ms: f64,
        decision: String,
        note: Option<String>,
    },
    Cancel {
        now_mono_ms: f64,
        reason: Option<String>,
    },
    Tick {
        now_mono_ms: f64,
    },
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct StartOptions {
    pub run_id: String,
    pub now_mono_ms: f64,
    pub wall_time_ms: i64,
    pub variables: BTreeMap<String, Value>,
    /// Optional step id to start from (trial runs). Recorded as a diagnostic.
    pub start_step_id: Option<String>,
    /// Stop after one step and wait for an explicit resume.
    pub single_step: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct RecoveredRun {
    pub run_id: String,
    pub state: EngineState,
    pub last_event_seq: u64,
    pub last_step_id: Option<String>,
    pub terminated: bool,
    pub may_have_side_effects: bool,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone)]
pub(super) struct CompensationContext {
    pub(super) resume_index: Option<usize>,
    pub(super) finish_error: Option<BridgeError>,
    pub(super) source_step: String,
}

pub(super) fn err(code: &str, message: &str) -> BridgeError {
    BridgeError::new(code, message)
}

pub(super) fn state_for_directive(directive: &Directive) -> EngineState {
    match directive {
        Directive::ResolveTarget { .. } | Directive::PerformAction { .. } => EngineState::Running,
        Directive::AwaitCondition { .. } | Directive::AwaitTimer { .. } => {
            EngineState::WaitingCondition
        }
        Directive::AwaitApproval { .. } => EngineState::PausedForApproval,
        Directive::AwaitDisambiguation { .. } => EngineState::PausedForDisambiguation,
        Directive::AwaitOutcomeDecision { .. } => EngineState::PausedForOutcome,
        Directive::AwaitRecovery { .. } => EngineState::PausedForRecovery,
        Directive::Finished { .. } => EngineState::OutcomeUnknown,
    }
}
