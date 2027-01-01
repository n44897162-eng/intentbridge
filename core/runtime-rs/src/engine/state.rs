//! Engine struct, lifecycle transitions (load, validate, arm, start), snapshot, and reset.

use super::types::{
    err, BridgeError, CompensationContext, EngineConfig, EngineState, Pending, Phase,
    ResolvedTarget, StartOptions, StepOutput,
};
use crate::events::RunEvent;
use crate::ir::{validate_flow, Flow, ValidationIssue};
use ib_anchor::RankedCandidate;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

pub struct Engine {
    pub(super) config: EngineConfig,
    pub(super) flow: Option<Flow>,
    pub(super) state: EngineState,
    pub(super) issues: Vec<ValidationIssue>,
    pub(super) run_id: String,
    pub(super) seq: u64,
    pub(super) events: Vec<RunEvent>,
    pub(super) pending_events: Vec<RunEvent>,
    pub(super) variables: BTreeMap<String, Value>,
    pub(super) sensitive_variables: BTreeSet<String>,
    pub(super) step_index: usize,
    pub(super) steps_executed: u64,
    pub(super) branch_jumps: u64,
    pub(super) started_mono: f64,
    pub(super) now: f64,
    pub(super) wall_base_ms: i64,
    pub(super) last_now: f64,
    pub(super) phase: Phase,
    pub(super) pre_index: usize,
    pub(super) post_index: usize,
    pub(super) step_deadline: f64,
    pub(super) attempt: u32,
    pub(super) attempt_id: String,
    pub(super) resolved: Option<ResolvedTarget>,
    pub(super) manual_override: bool,
    pub(super) last_error: Option<BridgeError>,
    pub(super) last_ranking: Vec<RankedCandidate>,
    pub(super) pending: Pending,
    pub(super) last_directive: Option<super::types::Directive>,
    pub(super) resume_directive: Option<super::types::Directive>,
    pub(super) pause_resume_pending: Option<Pending>,
    pub(super) recovery_step: Option<usize>,
    pub(super) compensation: Option<CompensationContext>,
    pub(super) side_effect_pending: bool,
    pub(super) attempted_writes: u64,
    pub(super) confirmed_writes: u64,
    pub(super) finished_output: bool,
    pub(super) approval_granted_for: Option<String>,
    pub(super) prepared_attempt: Option<String>,
    pub(super) single_step: bool,
    pub(super) scroll_attempts: u32,
    pub(super) attempt_offset: u32,
    pub(super) recovery_reason: Option<String>,
}

impl Engine {
    pub fn new() -> Self {
        Self::with_config(EngineConfig::default())
    }

    pub fn with_config(config: EngineConfig) -> Self {
        Self {
            config,
            flow: None,
            state: EngineState::Draft,
            issues: Vec::new(),
            run_id: String::new(),
            seq: 0,
            events: Vec::new(),
            pending_events: Vec::new(),
            variables: BTreeMap::new(),
            sensitive_variables: BTreeSet::new(),
            step_index: 0,
            steps_executed: 0,
            branch_jumps: 0,
            started_mono: 0.0,
            now: 0.0,
            wall_base_ms: 0,
            last_now: 0.0,
            phase: Phase::Pre,
            pre_index: 0,
            post_index: 0,
            step_deadline: 0.0,
            attempt: 0,
            attempt_id: String::new(),
            resolved: None,
            manual_override: false,
            last_error: None,
            last_ranking: Vec::new(),
            pending: Pending::Idle,
            last_directive: None,
            resume_directive: None,
            pause_resume_pending: None,
            recovery_step: None,
            compensation: None,
            side_effect_pending: false,
            attempted_writes: 0,
            confirmed_writes: 0,
            finished_output: false,
            approval_granted_for: None,
            prepared_attempt: None,
            single_step: false,
            scroll_attempts: 0,
            attempt_offset: 0,
            recovery_reason: None,
        }
    }

    pub fn state(&self) -> EngineState {
        self.state
    }

    pub fn events(&self) -> &[RunEvent] {
        &self.events
    }

    pub fn issues(&self) -> &[ValidationIssue] {
        &self.issues
    }

    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    pub fn load_value(&mut self, flow: Flow) -> Result<Vec<ValidationIssue>, BridgeError> {
        let issues = validate_flow(&flow, false, &self.config.validation_limits());
        self.issues = issues.clone();
        if issues.iter().any(|issue| issue.severity == "error") {
            self.flow = Some(flow);
            self.state = EngineState::Draft;
            return Err(err("INVALID_IR", "flow failed semantic validation")
                .with_detail(json!({ "issues": issues })));
        }
        self.flow = Some(flow);
        self.state = EngineState::Draft;
        Ok(issues)
    }

    pub fn load_json(&mut self, json_text: &str) -> Result<Vec<ValidationIssue>, BridgeError> {
        let flow: Flow = serde_json::from_str(json_text).map_err(|error| {
            err("INVALID_IR", "flow is not structurally valid")
                .with_detail(json!({ "parse_error": error.to_string() }))
        })?;
        self.load_value(flow)
    }

    pub fn validate(&mut self) -> Result<Vec<ValidationIssue>, BridgeError> {
        if self.state != EngineState::Draft {
            return Err(err("INVALID_STATE", "validate requires DRAFT"));
        }
        let flow = self
            .flow
            .as_ref()
            .ok_or_else(|| err("INVALID_STATE", "no flow loaded"))?;
        let issues = validate_flow(flow, true, &self.config.validation_limits());
        self.issues = issues.clone();
        if issues.iter().any(|issue| issue.severity == "error") {
            return Err(err("INVALID_IR", "flow failed execution validation")
                .with_detail(json!({ "issues": issues })));
        }
        self.state = EngineState::Validated;
        Ok(issues)
    }

    pub fn arm(&mut self) -> Result<(), BridgeError> {
        if self.state != EngineState::Validated {
            return Err(err("INVALID_STATE", "arm requires VALIDATED"));
        }
        self.state = EngineState::Armed;
        Ok(())
    }

    pub fn start(&mut self, options: StartOptions) -> Result<StepOutput, BridgeError> {
        if self.state != EngineState::Armed {
            return Err(err("INVALID_STATE", "start requires ARMED"));
        }
        if options.run_id.trim().is_empty() {
            return Err(err("INVALID_IR", "run_id is required"));
        }
        let flow = self
            .flow
            .as_ref()
            .ok_or_else(|| err("INVALID_STATE", "no flow loaded"))?
            .clone();
        self.run_id = options.run_id;
        self.seq = 0;
        self.events.clear();
        self.pending_events.clear();
        self.now = options.now_mono_ms;
        self.last_now = options.now_mono_ms;
        self.started_mono = options.now_mono_ms;
        self.wall_base_ms = options.wall_time_ms;
        self.steps_executed = 0;
        self.branch_jumps = 0;
        self.variables.clear();
        self.sensitive_variables.clear();
        for variable in &flow.variables {
            if let Some(default) = &variable.default {
                self.variables
                    .insert(variable.name.clone(), default.clone());
            }
            if variable.sensitive.unwrap_or(false) {
                self.sensitive_variables.insert(variable.name.clone());
            }
        }
        for (name, value) in options.variables {
            let sensitive = flow
                .variables
                .iter()
                .find(|variable| variable.name == name)
                .map(|variable| variable.sensitive.unwrap_or(false))
                .unwrap_or(false);
            if sensitive {
                self.sensitive_variables.insert(name.clone());
            }
            self.variables.insert(name, value);
        }
        for variable in &flow.variables {
            if variable.required.unwrap_or(false) && !self.variables.contains_key(&variable.name) {
                return Err(err("INVALID_IR", "required variable is missing")
                    .with_detail(json!({ "variable": variable.name })));
            }
        }
        self.single_step = options.single_step;
        let start_index = if let Some(step_id) = &options.start_step_id {
            match flow.steps.iter().position(|step| &step.id == step_id) {
                Some(index) => index,
                None => {
                    return Err(err("INVALID_IR", "start_step_id does not exist")
                        .with_detail(json!({ "step_id": step_id })));
                }
            }
        } else {
            0
        };
        self.state = EngineState::Running;
        self.emit(
            "RunStarted",
            None,
            None,
            json!({
                "flow_id": flow.flow_id,
                "revision": flow.revision,
                "platform": flow.platform,
                "app_scope": flow.app_scope.value,
            }),
        );
        if options.start_step_id.is_some() || options.single_step {
            self.emit(
                "Diagnostic",
                None,
                None,
                json!({
                    "reason": "trial_run_options",
                    "start_step_id": options.start_step_id,
                    "single_step": options.single_step,
                }),
            );
        }
        self.begin_step(start_index)
    }

    pub fn snapshot(&self) -> Value {
        json!({
            "state": self.state.as_str(),
            "run_id": self.run_id,
            "seq": self.seq,
            "step_index": self.step_index,
            "steps_executed": self.steps_executed,
            "attempt": self.attempt,
            "attempt_id": self.attempt_id,
            "variables": self.variables.iter().map(|(name, value)| {
                if self.sensitive_variables.contains(name) {
                    (name.clone(), json!("«redacted»"))
                } else {
                    (name.clone(), value.clone())
                }
            }).collect::<Map<String, Value>>(),
            "sensitive_variables": self.sensitive_variables,
            "events": self.events,
        })
    }

    pub fn reset_run(&mut self) {
        self.run_id.clear();
        self.seq = 0;
        self.events.clear();
        self.pending_events.clear();
        self.state = EngineState::Armed;
        self.finished_output = false;
        self.pending = Pending::Idle;
        self.last_directive = None;
        self.resume_directive = None;
        self.pause_resume_pending = None;
        self.attempted_writes = 0;
        self.confirmed_writes = 0;
        self.side_effect_pending = false;
        self.compensation = None;
        self.attempt_offset = 0;
        self.recovery_step = None;
        self.recovery_reason = None;
        self.scroll_attempts = 0;
        self.attempt = 0;
        self.attempt_id.clear();
        self.resolved = None;
        self.manual_override = false;
        self.last_error = None;
        self.last_ranking.clear();
        self.prepared_attempt = None;
        self.approval_granted_for = None;
        self.single_step = false;
        self.step_index = 0;
        self.steps_executed = 0;
        self.branch_jumps = 0;
        self.phase = Phase::Pre;
        self.pre_index = 0;
        self.post_index = 0;
        self.step_deadline = 0.0;
    }
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}
