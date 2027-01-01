//! Step execution lifecycle: planning, conditions, actions, scrolling, and branching.

use super::helpers::preview_params_with_secrets;
use super::state::Engine;
use super::types::{
    err, ApprovalSummary, BridgeError, Directive, EngineState, Pending, Phase, Purpose, StepOutput,
};
use crate::conditions::{evaluate, EvalContext, Facts};
use crate::ir::{Action, Condition, Step};
use serde_json::{json, Value};

impl Engine {
    pub(super) fn begin_step(&mut self, index: usize) -> Result<StepOutput, BridgeError> {
        let flow = self.flow()?;
        if index >= flow.steps.len() {
            return self.finish_succeeded();
        }
        if self.now - self.started_mono > self.config.max_runtime_ms {
            return self
                .finish_failed(err("TIMEOUT", "run exceeded max_runtime_ms").retryable(false));
        }
        self.steps_executed += 1;
        if self.steps_executed > self.config.max_steps_per_run as u64 {
            return self.finish_failed(
                err("RUNTIME_LIMIT_EXCEEDED", "run exceeded max_steps_per_run").retryable(false),
            );
        }
        let step = flow.steps[index].clone();
        self.step_index = index;
        self.phase = Phase::Pre;
        self.pre_index = 0;
        self.post_index = 0;
        self.attempt = self.attempt_offset;
        self.attempt_offset = 0;
        self.attempt_id.clear();
        self.resolved = None;
        self.manual_override = false;
        self.last_error = None;
        self.approval_granted_for = None;
        self.prepared_attempt = None;
        self.scroll_attempts = 0;
        self.step_deadline = self.now
            + step
                .timeout_ms
                .or(flow
                    .defaults
                    .as_ref()
                    .and_then(|defaults| defaults.timeout_ms))
                .map(|value| value as f64)
                .unwrap_or(self.config.default_timeout_ms);
        self.set_state(EngineState::Running);
        self.emit(
            "StepPlanned",
            Some(step.id.clone()),
            None,
            json!({
                "index": index,
                "action": step.action.as_str(),
                "risk": self.risk(&step),
            }),
        );
        if !self.permission_ok(&step) {
            let error = err(
                "PERMISSION_DENIED",
                "flow lacks the permission required by this step",
            );
            return self.fail_step(error);
        }
        if step.preconditions.is_empty() {
            return self.after_preconditions();
        }
        self.request_condition(Purpose::Pre, 0)
    }

    fn finish_end_step(&mut self, step: &Step) -> Result<StepOutput, BridgeError> {
        let status = step
            .params
            .as_ref()
            .and_then(|params| params.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("success");
        self.attempt_id = format!("{}-s{}-end", self.run_id_short(), self.step_index);
        if status == "success" {
            self.emit(
                "StepSucceeded",
                Some(step.id.clone()),
                Some(self.attempt_id.clone()),
                json!({ "action": "end" }),
            );
            return self.finish_succeeded();
        }
        let message = step
            .params
            .as_ref()
            .and_then(|params| params.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("flow ended with failure");
        self.finish_failed(err("POSTCONDITION_FAILED", message))
    }

    pub(super) fn after_preconditions(&mut self) -> Result<StepOutput, BridgeError> {
        let step = self.step()?;
        match step.action {
            Action::Wait => self.request_condition(Purpose::Wait, 0),
            Action::Assert => self.request_condition(Purpose::Assert, 0),
            Action::Branch => self.request_condition(Purpose::Branch, 0),
            Action::SetVariable => {
                let params = step.params.clone().unwrap_or_else(|| json!({}));
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| err("INVALID_IR", "set-variable requires name"))?
                    .to_string();
                let raw = params
                    .get("value")
                    .cloned()
                    .ok_or_else(|| err("INVALID_IR", "set-variable requires value"))?;
                let value = self.resolve_value(&raw)?;
                let sensitive = params
                    .get("sensitive")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.variables.insert(name.clone(), value);
                if sensitive {
                    self.sensitive_variables.insert(name.clone());
                }
                self.emit(
                    "VariableSet",
                    Some(step.id.clone()),
                    None,
                    json!({ "name": name, "sensitive": sensitive }),
                );
                self.complete_step_success()
            }
            Action::Compensate => {
                let params = step.params.clone().unwrap_or_else(|| json!({}));
                let target_id = params
                    .get("compensation_step_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| err("INVALID_IR", "compensate requires compensation_step_id"))?;
                self.jump_to_compensation(target_id, None)
            }
            Action::End => self.finish_end_step(&step),
            _ => {
                if step.target.is_some() {
                    self.begin_resolve()
                } else {
                    self.perform_action()
                }
            }
        }
    }

    pub(super) fn condition_at(
        &self,
        purpose: Purpose,
        index: usize,
    ) -> Result<Condition, BridgeError> {
        let step = self.step()?;
        let condition = match purpose {
            Purpose::Pre => step.preconditions.get(index).cloned(),
            Purpose::Post => step.postconditions.get(index).cloned(),
            Purpose::Wait | Purpose::Assert => step
                .params
                .as_ref()
                .and_then(|params| params.get("condition"))
                .cloned()
                .and_then(|value| serde_json::from_value::<Condition>(value).ok()),
            Purpose::Branch => step
                .params
                .as_ref()
                .and_then(|params| params.get("condition"))
                .cloned()
                .and_then(|value| serde_json::from_value::<Condition>(value).ok()),
            Purpose::ScrollBoundary => step
                .params
                .as_ref()
                .and_then(|params| params.get("boundary_condition"))
                .cloned()
                .and_then(|value| serde_json::from_value::<Condition>(value).ok()),
        };
        let condition =
            condition.ok_or_else(|| err("INVALID_IR", "condition is missing or invalid"))?;
        self.resolve_condition(condition)
    }

    pub(super) fn request_condition(
        &mut self,
        purpose: Purpose,
        index: usize,
    ) -> Result<StepOutput, BridgeError> {
        let step = self.step()?;
        let condition = self.condition_at(purpose, index)?;
        let deadline = if purpose == Purpose::Branch {
            (self.now + 5_000.0).min(self.step_deadline)
        } else {
            self.step_deadline
        };
        let condition_id = format!(
            "{}-{}-{}",
            if self.attempt_id.is_empty() {
                format!("s{}", self.step_index)
            } else {
                self.attempt_id.clone()
            },
            purpose.as_str(),
            index
        );
        let poll = if purpose == Purpose::Branch {
            0.0
        } else {
            50.0
        };
        self.pending = Pending::Condition {
            step_id: step.id.clone(),
            condition_id: condition_id.clone(),
            purpose,
            deadline,
            round: 0,
        };
        self.set_state(EngineState::WaitingCondition);
        Ok(self.output(Directive::AwaitCondition {
            step_id: step.id,
            attempt_id: self.attempt_id.clone(),
            condition_id,
            condition: serde_json::to_value(&condition).unwrap_or(Value::Null),
            purpose: purpose.as_str().to_string(),
            deadline_mono_ms: deadline,
            poll_after_ms: poll,
        }))
    }

    pub(super) fn perform_action(&mut self) -> Result<StepOutput, BridgeError> {
        let step = self.step()?;
        if self.prepared_attempt.as_deref() != Some(self.attempt_id.as_str()) {
            self.attempt += 1;
            self.attempt_id = format!(
                "{}-s{}-a{}",
                self.run_id_short(),
                self.step_index,
                self.attempt
            );
        }
        if self.approval_required(&step)
            && self.approval_granted_for.as_deref() != Some(self.attempt_id.as_str())
        {
            self.prepared_attempt = Some(self.attempt_id.clone());
            let sensitive_values: Vec<String> = self
                .sensitive_variables
                .iter()
                .filter_map(|name| self.variables.get(name))
                .map(|value| match value {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                })
                .filter(|value| !value.is_empty())
                .collect();
            let summary = ApprovalSummary {
                action: step.action.as_str().to_string(),
                risk: self.risk(&step),
                step_name: step.name.clone(),
                target_label: self.target_label(),
                params_preview: preview_params_with_secrets(
                    &step.params.clone().unwrap_or_else(|| json!({})),
                    &sensitive_values,
                ),
                reasons: self
                    .last_ranking
                    .iter()
                    .find(|item| {
                        self.resolved
                            .as_ref()
                            .map(|resolved| resolved.candidate_id == item.candidate.candidate_id)
                            .unwrap_or(false)
                    })
                    .map(|item| item.reasons.clone())
                    .unwrap_or_default(),
            };
            self.pending = Pending::Approval {
                step_id: step.id.clone(),
                attempt_id: self.attempt_id.clone(),
            };
            self.set_state(EngineState::PausedForApproval);
            self.emit(
                "ApprovalRequested",
                Some(step.id.clone()),
                Some(self.attempt_id.clone()),
                json!({ "risk": summary.risk, "action": summary.action }),
            );
            self.emit(
                "RunPaused",
                Some(step.id.clone()),
                Some(self.attempt_id.clone()),
                json!({ "reason": "approval" }),
            );
            return Ok(self.output(Directive::AwaitApproval {
                step_id: step.id,
                attempt_id: self.attempt_id.clone(),
                summary,
            }));
        }
        self.prepared_attempt = None;
        self.phase = Phase::Action;
        let params = step.params.clone().unwrap_or_else(|| json!({})).clone();
        let resolved_params = self.resolve_value(&params)?;
        let sensitive_values: Vec<String> = self
            .sensitive_variables
            .iter()
            .filter_map(|name| self.variables.get(name))
            .map(|value| match value {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            })
            .filter(|value| !value.is_empty())
            .collect();
        let preview = preview_params_with_secrets(&resolved_params, &sensitive_values);
        let idempotency = self.idempotency_key(&step);
        if step.action == Action::Scroll {
            self.scroll_attempts += 1;
        }
        if step.action.is_mutating() {
            self.attempted_writes += 1;
            self.side_effect_pending = true;
        }
        self.emit(
            "ActionAttempted",
            Some(step.id.clone()),
            Some(self.attempt_id.clone()),
            json!({
                "action": step.action.as_str(),
                "attempt": self.attempt,
                "resolved": self.resolved,
                "manual_override": self.manual_override,
                "params_preview": preview,
                "idempotency_key": idempotency,
                "risk": self.risk(&step),
            }),
        );
        let risk = self.risk(&step);
        let target_json = step
            .target
            .as_ref()
            .map(|target| serde_json::to_value(target).unwrap_or(Value::Null));
        self.pending = Pending::Action {
            step_id: step.id.clone(),
            attempt_id: self.attempt_id.clone(),
        };
        self.set_state(EngineState::Running);
        Ok(self.output(Directive::PerformAction {
            step_id: step.id,
            attempt_id: self.attempt_id.clone(),
            action: step.action.as_str().to_string(),
            params: resolved_params,
            target: target_json,
            risk,
            idempotency_key: idempotency,
            resolved: self.resolved.clone(),
            params_preview: preview,
        }))
    }

    fn request_scroll_boundary(&mut self) -> Result<StepOutput, BridgeError> {
        let step = self.step()?;
        let boundary = step
            .params
            .as_ref()
            .and_then(|params| params.get("boundary_condition"))
            .cloned()
            .ok_or_else(|| err("INVALID_IR", "scroll boundary condition is missing"))?;
        let condition: Condition = serde_json::from_value(boundary)
            .map_err(|_| err("INVALID_IR", "scroll boundary condition is invalid"))?;
        let condition = self.resolve_condition(condition)?;
        let condition_id = format!(
            "{}-boundary-0",
            if self.attempt_id.is_empty() {
                format!("s{}", self.step_index)
            } else {
                self.attempt_id.clone()
            }
        );
        self.pending = Pending::Condition {
            step_id: step.id.clone(),
            condition_id: condition_id.clone(),
            purpose: Purpose::ScrollBoundary,
            deadline: self.step_deadline,
            round: 0,
        };
        self.set_state(EngineState::WaitingCondition);
        Ok(self.output(Directive::AwaitCondition {
            step_id: step.id,
            attempt_id: self.attempt_id.clone(),
            condition_id,
            condition: serde_json::to_value(&condition).unwrap_or(Value::Null),
            purpose: "boundary".into(),
            deadline_mono_ms: self.step_deadline,
            poll_after_ms: 80.0,
        }))
    }

    pub(super) fn on_action_done(
        &mut self,
        step_id: &str,
        attempt_id: &str,
        outcome: &str,
        error: Option<BridgeError>,
        facts: Option<Facts>,
        text: Option<String>,
    ) -> Result<StepOutput, BridgeError> {
        let step = self.step()?;
        if step.id != step_id || self.attempt_id != attempt_id {
            return Err(err(
                "INVALID_STATE",
                "action result does not match the pending action",
            ));
        }
        let scope_violation = facts
            .as_ref()
            .map(|facts| !self.scope_matches(facts.app_scope.as_deref()))
            .unwrap_or(false);
        match outcome {
            "unknown" => {
                let mut bridge =
                    error.unwrap_or_else(|| err("OUTCOME_UNKNOWN", "action outcome is unknown"));
                bridge.code = "OUTCOME_UNKNOWN".into();
                return self.pause_outcome(bridge, "attempted");
            }
            "failed" => {
                let bridge = error
                    .unwrap_or_else(|| err("INTERNAL_ERROR", "action failed without an error"));
                if !step.action.is_mutating() {
                    self.side_effect_pending = false;
                }
                return self.handle_action_failure(bridge);
            }
            "succeeded" => {
                if scope_violation {
                    if step.action.is_mutating() {
                        return self.pause_outcome(
                            err(
                                "APP_SCOPE_VIOLATION",
                                "action completed outside the app scope",
                            )
                            .retryable(false),
                            "attempted",
                        );
                    }
                    return self.fail_step(
                        err(
                            "APP_SCOPE_VIOLATION",
                            "action completed outside the app scope",
                        )
                        .retryable(false),
                    );
                }
            }
            other => {
                return Err(err("INVALID_STATE", "unknown action outcome")
                    .with_detail(json!({ "outcome": other })));
            }
        }
        if step.action.is_mutating() {
            self.confirmed_writes += 1;
        }
        if step.action == Action::ReadText {
            let params = step.params.clone().unwrap_or_else(|| json!({}));
            let name = params
                .get("output_variable")
                .and_then(Value::as_str)
                .ok_or_else(|| err("INVALID_IR", "read-text requires output_variable"))?
                .to_string();
            let sensitive = params
                .get("sensitive")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let value = text
                .or_else(|| facts.and_then(|facts| facts.text))
                .unwrap_or_default();
            let truncated = params
                .get("max_chars")
                .and_then(Value::as_u64)
                .map(|max| value.chars().take(max as usize).collect::<String>())
                .unwrap_or(value);
            self.variables
                .insert(name.clone(), Value::String(truncated));
            if sensitive {
                self.sensitive_variables.insert(name.clone());
            }
            self.emit(
                "VariableSet",
                Some(step.id.clone()),
                Some(attempt_id.to_string()),
                json!({ "name": name, "sensitive": sensitive }),
            );
        }
        if step.action == Action::Scroll {
            let has_boundary = step
                .params
                .as_ref()
                .and_then(|params| params.get("boundary_condition"))
                .is_some();
            if has_boundary {
                return self.request_scroll_boundary();
            }
        }
        if step.postconditions.is_empty() {
            return self.complete_step_success();
        }
        self.phase = Phase::Post;
        self.post_index = 0;
        self.request_condition(Purpose::Post, 0)
    }

    fn handle_action_failure(&mut self, error: BridgeError) -> Result<StepOutput, BridgeError> {
        let step = self.step()?;
        self.last_error = Some(error.clone());
        if self.attempt < self.max_attempts(&step) && self.retryable_failure(&step, &error) {
            self.emit(
                "Diagnostic",
                Some(step.id.clone()),
                Some(self.attempt_id.clone()),
                json!({ "reason": "retry", "attempt": self.attempt, "error": error }),
            );
            let wake = self.now + self.backoff(self.attempt, self.config.retry_backoff_ms);
            self.phase = Phase::Resolve;
            self.pending = Pending::Timer { wake_at: wake };
            self.set_state(EngineState::WaitingCondition);
            return Ok(self.output(Directive::AwaitTimer {
                step_id: Some(step.id),
                wake_at_mono_ms: wake,
                reason: "action_retry".into(),
            }));
        }
        self.fail_step(error)
    }

    pub(super) fn on_observation(
        &mut self,
        condition_id: &str,
        facts: Facts,
    ) -> Result<StepOutput, BridgeError> {
        let step = self.step()?;
        let (pending_step, pending_condition, purpose, deadline, round) = match &self.pending {
            Pending::Condition {
                step_id,
                condition_id,
                purpose,
                deadline,
                round,
            } => (
                step_id.clone(),
                condition_id.clone(),
                *purpose,
                *deadline,
                *round,
            ),
            _ => return Err(err("INVALID_STATE", "no condition is pending")),
        };
        if pending_step != step.id || pending_condition != condition_id {
            return Err(err(
                "INVALID_STATE",
                "observation does not match the pending condition",
            ));
        }
        if !self.scope_matches(facts.app_scope.as_deref()) {
            return Ok(self.pause_for_scope(facts.app_scope.as_deref()));
        }
        let condition = self.condition_at(
            purpose,
            if purpose == Purpose::Post {
                self.post_index
            } else {
                self.pre_index
            },
        )?;
        let expected_scope = self
            .flow
            .as_ref()
            .map(|flow| flow.app_scope.value.clone())
            .unwrap_or_default();
        let anchor = self.config.anchor();
        let outcome = evaluate(
            &condition,
            &EvalContext {
                facts: &facts,
                variables: &self.variables,
                anchor: &anchor,
                scope: Some(&expected_scope),
            },
        );
        self.emit(
            "ObservationRecorded",
            Some(step.id.clone()),
            Some(self.attempt_id.clone()).filter(|id| !id.is_empty()),
            json!({
                "condition_id": condition_id,
                "kind": condition.kind(),
                "purpose": purpose.as_str(),
                "satisfied": outcome.satisfied,
                "detail": outcome.detail,
                "round": round,
            }),
        );
        if purpose == Purpose::Branch {
            return self.branch_decision(outcome.satisfied);
        }
        if purpose == Purpose::ScrollBoundary && !outcome.satisfied {
            let step = self.step()?;
            let max_attempts = step
                .params
                .as_ref()
                .and_then(|params| params.get("max_attempts"))
                .and_then(Value::as_u64)
                .unwrap_or(5)
                .max(1);
            if (self.scroll_attempts as u64) < max_attempts && self.now < deadline {
                return self.perform_action();
            }
            return self.fail_step(
                err(
                    "TIMEOUT",
                    "scroll did not reach its boundary within max_attempts",
                )
                .with_detail(
                    json!({ "attempts": self.scroll_attempts, "max_attempts": max_attempts }),
                ),
            );
        }
        if outcome.satisfied {
            self.set_state(EngineState::Running);
            match purpose {
                Purpose::Pre => {
                    self.pre_index += 1;
                    let total = step.preconditions.len();
                    if self.pre_index < total {
                        return self.request_condition(Purpose::Pre, self.pre_index);
                    }
                    self.after_preconditions()
                }
                Purpose::Post => {
                    self.post_index += 1;
                    let total = step.postconditions.len();
                    if self.post_index < total {
                        return self.request_condition(Purpose::Post, self.post_index);
                    }
                    self.complete_step_success()
                }
                Purpose::ScrollBoundary => {
                    let step = self.step()?;
                    if step.postconditions.is_empty() {
                        self.complete_step_success()
                    } else {
                        self.post_index = 0;
                        self.request_condition(Purpose::Post, 0)
                    }
                }
                Purpose::Wait | Purpose::Assert => self.complete_step_success(),
                Purpose::Branch => self.branch_decision(true),
            }
        } else if self.now >= deadline {
            self.condition_timeout(purpose, round)
        } else {
            let poll = self.backoff(round, 50.0);
            self.pending = Pending::Condition {
                step_id: step.id.clone(),
                condition_id: condition_id.to_string(),
                purpose,
                deadline,
                round: round + 1,
            };
            Ok(self.output(Directive::AwaitCondition {
                step_id: step.id,
                attempt_id: self.attempt_id.clone(),
                condition_id: condition_id.to_string(),
                condition: serde_json::to_value(&condition).unwrap_or(Value::Null),
                purpose: purpose.as_str().to_string(),
                deadline_mono_ms: deadline,
                poll_after_ms: poll,
            }))
        }
    }

    pub(super) fn condition_timeout(
        &mut self,
        purpose: Purpose,
        _round: u32,
    ) -> Result<StepOutput, BridgeError> {
        match purpose {
            Purpose::Pre => self.fail_step(err(
                "PRECONDITION_FAILED",
                "precondition did not hold before timeout",
            )),
            Purpose::Wait => self.fail_step(err("TIMEOUT", "wait condition timed out")),
            Purpose::Assert => self
                .fail_step(err("POSTCONDITION_FAILED", "assertion did not hold").retryable(true)),
            Purpose::Post => self.postcondition_failed("postcondition_timeout"),
            Purpose::ScrollBoundary => {
                self.fail_step(err("TIMEOUT", "scroll boundary condition timed out"))
            }
            Purpose::Branch => self.branch_decision(false),
        }
    }

    fn postcondition_failed(&mut self, last_known: &str) -> Result<StepOutput, BridgeError> {
        let step = self.step()?;
        if step.action.is_mutating() {
            return self.pause_outcome(
                err(
                    "POSTCONDITION_FAILED",
                    "action completed but its postcondition did not hold",
                ),
                last_known,
            );
        }
        self.attempt += 1;
        if self.attempt < self.max_attempts(&step) {
            let wake = self.now + self.backoff(self.attempt, self.config.retry_backoff_ms);
            let timeout = step
                .timeout_ms
                .or_else(|| {
                    self.flow
                        .as_ref()
                        .and_then(|flow| flow.defaults.as_ref())
                        .and_then(|defaults| defaults.timeout_ms)
                })
                .map(|value| value as f64)
                .unwrap_or(self.config.default_timeout_ms);
            self.step_deadline = wake + timeout;
            self.phase = Phase::Post;
            self.pending = Pending::Timer { wake_at: wake };
            self.set_state(EngineState::WaitingCondition);
            return Ok(self.output(Directive::AwaitTimer {
                step_id: Some(step.id),
                wake_at_mono_ms: wake,
                reason: "postcondition_retry".into(),
            }));
        }
        self.fail_step(err(
            "POSTCONDITION_FAILED",
            "postcondition did not hold after read-only action",
        ))
    }

    fn branch_decision(&mut self, matched: bool) -> Result<StepOutput, BridgeError> {
        let step = self.step()?;
        let params = step.params.clone().unwrap_or_else(|| json!({}));
        self.emit(
            "StepSucceeded",
            Some(step.id.clone()),
            Some(self.attempt_id.clone()).filter(|id| !id.is_empty()),
            json!({ "action": "branch", "matched": matched }),
        );
        let next_id = if matched {
            params.get("goto_step_id").and_then(Value::as_str)
        } else {
            params.get("else_step_id").and_then(Value::as_str)
        };
        match next_id {
            Some(id) => self.jump_to_step(id),
            None => {
                let next = self.step_index + 1;
                self.begin_step(next)
            }
        }
    }

    pub(super) fn jump_to_step(&mut self, step_id: &str) -> Result<StepOutput, BridgeError> {
        let flow = self.flow()?;
        let index = flow
            .steps
            .iter()
            .position(|step| step.id == step_id)
            .ok_or_else(|| {
                err("INVALID_IR", "jump target does not exist")
                    .with_detail(json!({ "step_id": step_id }))
            })?;
        self.branch_jumps += 1;
        if self.branch_jumps > self.config.max_branch_jumps as u64 {
            return self.finish_failed(
                err("RUNTIME_LIMIT_EXCEEDED", "max branch jumps exceeded").retryable(false),
            );
        }
        self.begin_step(index)
    }

    pub(super) fn complete_step_success(&mut self) -> Result<StepOutput, BridgeError> {
        let step = self.step()?;
        self.side_effect_pending = false;
        self.emit(
            "StepSucceeded",
            Some(step.id.clone()),
            Some(self.attempt_id.clone()).filter(|id| !id.is_empty()),
            json!({
                "action": step.action.as_str(),
                "resolved": self.resolved,
                "manual_override": self.manual_override,
            }),
        );
        self.phase = Phase::Complete;
        if self.single_step {
            self.single_step = false;
            self.emit(
                "RunPaused",
                Some(step.id.clone()),
                Some(self.attempt_id.clone()).filter(|id: &String| !id.is_empty()),
                json!({ "reason": "single_step" }),
            );
            self.set_state(EngineState::PausedForRecovery);
            self.pending = Pending::Recovery {
                reason: "single_step".into(),
                options: vec!["resume".into(), "stop".into()],
            };
            self.recovery_reason = Some("single_step".into());
            self.recovery_step = Some(self.step_index + 1);
            return Ok(self.output(Directive::AwaitRecovery {
                step_id: Some(step.id),
                reason: "single_step".into(),
                options: vec!["resume".into(), "stop".into()],
                error: None,
            }));
        }
        if let Some(compensation) = self.compensation.take() {
            self.emit(
                "CompensationRecorded",
                Some(compensation.source_step.clone()),
                None,
                json!({ "compensation_step": step.id, "best_effort": true }),
            );
            if let Some(error) = compensation.finish_error {
                return self.finish_failed(error);
            }
            if let Some(resume) = compensation.resume_index {
                return self.begin_step(resume);
            }
            return self.finish_succeeded();
        }
        let next = self.step_index + 1;
        self.begin_step(next)
    }
}
