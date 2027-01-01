//! Host input submission and timer/deadline tick progression.

use super::state::Engine;
use super::types::{
    err, state_for_directive, BridgeError, Directive, EngineInput, EngineState, Pending, Phase,
    Purpose, ResolvedTarget, StepOutput,
};
use crate::ir::Action;
use serde_json::{json, Value};

impl Engine {
    /// Entry point for host responses. Every input is validated against the
    /// pending directive before it can change state.
    pub fn submit(&mut self, input: EngineInput) -> Result<StepOutput, BridgeError> {
        let now = match &input {
            EngineInput::Candidates { now_mono_ms, .. }
            | EngineInput::ActionDone { now_mono_ms, .. }
            | EngineInput::Observation { now_mono_ms, .. }
            | EngineInput::Approval { now_mono_ms, .. }
            | EngineInput::Disambiguation { now_mono_ms, .. }
            | EngineInput::OutcomeDecision { now_mono_ms, .. }
            | EngineInput::Pause { now_mono_ms }
            | EngineInput::RecoveryDecision { now_mono_ms, .. }
            | EngineInput::Cancel { now_mono_ms, .. }
            | EngineInput::Tick { now_mono_ms } => *now_mono_ms,
        };
        self.now_from(now)?;
        let maxed = !self.state.is_terminal()
            && !self.run_id.is_empty()
            && self.now - self.started_mono > self.config.max_runtime_ms;
        if maxed {
            if matches!(input, EngineInput::Cancel { .. }) {
                return self.finish_cancelled("run exceeded max_runtime_ms");
            }
            if !matches!(
                input,
                EngineInput::ActionDone { .. } | EngineInput::OutcomeDecision { .. }
            ) {
                if matches!(self.pending, Pending::Action { .. }) {
                    return self.pause_outcome(
                        err("TIMEOUT", "run exceeded max_runtime_ms").retryable(false),
                        "attempted",
                    );
                }
                return self
                    .finish_failed(err("TIMEOUT", "run exceeded max_runtime_ms").retryable(false));
            }
        }
        match input {
            EngineInput::Candidates {
                step_id,
                attempt_id,
                candidates,
                facts,
                ..
            } => {
                if !matches!(self.pending, Pending::Resolve { .. }) {
                    return Err(err("INVALID_STATE", "candidates are not pending"));
                }
                self.on_candidates(&step_id, &attempt_id, candidates, facts)
            }
            EngineInput::ActionDone {
                step_id,
                attempt_id,
                outcome,
                error,
                facts,
                text,
                ..
            } => {
                if !matches!(self.pending, Pending::Action { .. }) {
                    return Err(err("INVALID_STATE", "no action is pending"));
                }
                self.on_action_done(&step_id, &attempt_id, &outcome, error, facts, text)
            }
            EngineInput::Observation {
                step_id,
                condition_id,
                facts,
                ..
            } => {
                let step = self.step()?;
                if step.id != step_id {
                    return Err(err("INVALID_STATE", "observation step mismatch"));
                }
                self.on_observation(&condition_id, facts)
            }
            EngineInput::Approval {
                step_id,
                attempt_id,
                approved,
                approval_id,
                ..
            } => {
                if let Pending::Approval {
                    step_id: pending_step,
                    attempt_id: pending_attempt,
                } = &self.pending
                {
                    if *pending_step != step_id || *pending_attempt != attempt_id {
                        return Err(err(
                            "INVALID_STATE",
                            "approval does not match the pending request",
                        ));
                    }
                } else {
                    return Err(err("INVALID_STATE", "no approval is pending"));
                }
                if approved {
                    let step = self.step()?;
                    self.approval_granted_for = Some(attempt_id.clone());
                    self.set_state(EngineState::Running);
                    self.emit(
                        "ApprovalRequested",
                        Some(step.id.clone()),
                        Some(attempt_id.clone()),
                        json!({ "risk": self.risk(&step), "approved": true, "approval_id": approval_id }),
                    );
                    self.perform_action()
                } else {
                    self.set_state(EngineState::Running);
                    self.fail_step(err("APPROVAL_REQUIRED", "approval was denied"))
                }
            }
            EngineInput::Disambiguation {
                step_id,
                attempt_id,
                candidate_id,
                ..
            } => {
                let ids = match &self.pending {
                    Pending::Disambiguation {
                        step_id: pending_step,
                        attempt_id: pending_attempt,
                        ids,
                    } => {
                        if *pending_step != step_id || *pending_attempt != attempt_id {
                            return Err(err(
                                "INVALID_STATE",
                                "disambiguation does not match the pending request",
                            ));
                        }
                        ids.clone()
                    }
                    _ => return Err(err("INVALID_STATE", "no disambiguation is pending")),
                };
                if !ids.contains(&candidate_id) {
                    return Err(err(
                        "TARGET_AMBIGUOUS",
                        "selected candidate is not eligible",
                    ));
                }
                let chosen = self
                    .last_ranking
                    .iter()
                    .find(|item| item.candidate.candidate_id == candidate_id)
                    .cloned()
                    .ok_or_else(|| err("TARGET_AMBIGUOUS", "selected candidate is unknown"))?;
                self.resolved = Some(ResolvedTarget {
                    candidate_id,
                    score: chosen.total,
                    evidence: chosen.evidence,
                });
                self.manual_override = true;
                self.set_state(EngineState::Running);
                self.emit(
                    "Diagnostic",
                    Some(step_id.clone()),
                    Some(attempt_id.clone()),
                    json!({
                        "reason": "anchor_override",
                        "candidate_id": chosen.candidate.candidate_id,
                        "score": chosen.total,
                        "evidence": chosen.evidence,
                    }),
                );
                self.after_resolution()
            }
            EngineInput::OutcomeDecision {
                step_id,
                attempt_id,
                decision,
                ..
            } => {
                match &self.pending {
                    Pending::Outcome {
                        step_id: pending_step,
                        attempt_id: pending_attempt,
                    } => {
                        if *pending_step != step_id || *pending_attempt != attempt_id {
                            return Err(err("INVALID_STATE", "outcome decision does not match"));
                        }
                    }
                    _ => return Err(err("INVALID_STATE", "no outcome decision is pending")),
                }
                self.set_state(EngineState::Running);
                match decision.as_str() {
                    "succeeded" => {
                        self.emit(
                            "Diagnostic",
                            Some(step_id.clone()),
                            Some(attempt_id.clone()),
                            json!({ "reason": "outcome_confirmed_succeeded" }),
                        );
                        self.complete_step_success()
                    }
                    "failed" => {
                        self.side_effect_pending = false;
                        self.emit(
                            "Diagnostic",
                            Some(step_id.clone()),
                            Some(attempt_id.clone()),
                            json!({ "reason": "outcome_confirmed_failed" }),
                        );
                        self.fail_step(
                            err(
                                "POSTCONDITION_FAILED",
                                "side effect reported as failed by the user",
                            )
                            .retryable(false),
                        )
                    }
                    "retry" => {
                        let step = self.step()?;
                        self.emit(
                            "Diagnostic",
                            Some(step_id.clone()),
                            Some(attempt_id.clone()),
                            json!({ "reason": "manual_retry", "idempotency_key": self.idempotency_key(&step) }),
                        );
                        self.prepared_attempt = None;
                        if step.target.is_some() {
                            self.begin_resolve()
                        } else {
                            self.perform_action()
                        }
                    }
                    other => Err(err("INVALID_STATE", "unknown outcome decision")
                        .with_detail(json!({ "decision": other }))),
                }
            }
            EngineInput::Pause { .. } => {
                if self.state.is_terminal() {
                    return Err(err("INVALID_STATE", "run already finished"));
                }
                if matches!(self.pending, Pending::Recovery { .. }) {
                    return Err(err("INVALID_STATE", "run is already paused"));
                }
                if matches!(self.pending, Pending::Action { .. }) {
                    return Err(err(
                        "INVALID_STATE",
                        "cannot pause while a platform action is in flight",
                    ));
                }
                let step_id = self.step().ok().map(|step| step.id);
                self.emit(
                    "RunPaused",
                    step_id.clone(),
                    None,
                    json!({ "reason": "user_pause" }),
                );
                self.set_state(EngineState::PausedForRecovery);
                self.resume_directive = self.last_directive.clone();
                self.pause_resume_pending = Some(self.pending.clone());
                self.pending = Pending::Recovery {
                    reason: "user_pause".into(),
                    options: vec!["resume".into(), "stop".into()],
                };
                Ok(self.output(Directive::AwaitRecovery {
                    step_id,
                    reason: "user_pause".into(),
                    options: vec!["resume".into(), "stop".into()],
                    error: None,
                }))
            }
            EngineInput::RecoveryDecision { decision, .. } => {
                let (reason, options) = match &self.pending {
                    Pending::Recovery { reason, options } => (reason.clone(), options.clone()),
                    _ => return Err(err("INVALID_STATE", "no recovery decision is pending")),
                };
                if !options.contains(&decision) {
                    return Err(err("INVALID_STATE", "recovery option is not offered")
                        .with_detail(json!({ "options": options, "decision": decision })));
                }
                match decision.as_str() {
                    "resume" if reason == "single_step" => {
                        let index = self.recovery_step.unwrap_or(self.step_index + 1);
                        self.set_state(EngineState::Running);
                        self.begin_step(index)
                    }
                    "resume" => {
                        let directive = self
                            .resume_directive
                            .take()
                            .ok_or_else(|| err("INVALID_STATE", "nothing to resume"))?;
                        if let Some(pending) = self.pause_resume_pending.take() {
                            self.pending = pending;
                        }
                        self.set_state(state_for_directive(&directive));
                        Ok(self.output(directive))
                    }
                    "retry" => {
                        let index = self.recovery_step.unwrap_or(self.step_index);
                        self.attempt_offset = self.attempt;
                        self.set_state(EngineState::Running);
                        self.begin_step(index)
                    }
                    "skip" => {
                        let index = self.step_index + 1;
                        self.set_state(EngineState::Running);
                        self.begin_step(index)
                    }
                    "compensate" => {
                        let step = self.step()?;
                        let target = step
                            .compensation_step_id
                            .clone()
                            .ok_or_else(|| err("INVALID_STATE", "step has no compensation step"))?;
                        let error = self.last_error.clone().unwrap_or_else(|| {
                            err("POSTCONDITION_FAILED", "step failed before compensation")
                        });
                        self.set_state(EngineState::Running);
                        self.jump_to_compensation(&target, Some(error))
                    }
                    "stop" => {
                        let error = self
                            .last_error
                            .clone()
                            .unwrap_or_else(|| err("USER_CANCELLED", "user stopped after pause"));
                        if reason == "user_pause"
                            || reason == "app_scope_violation"
                            || reason == "single_step"
                        {
                            self.finish_cancelled(&reason)
                        } else {
                            self.finish_failed(error)
                        }
                    }
                    other => Err(err("INVALID_STATE", "unknown recovery decision")
                        .with_detail(json!({ "decision": other }))),
                }
            }
            EngineInput::Tick { .. } => self.on_tick(),
            EngineInput::Cancel { reason, .. } => {
                if self.state.is_terminal() {
                    return Err(err("INVALID_STATE", "run already finished"));
                }
                let reason = reason.unwrap_or_else(|| "user_cancelled".into());
                self.finish_cancelled(&reason)
            }
        }
    }

    fn on_tick(&mut self) -> Result<StepOutput, BridgeError> {
        match self.pending.clone() {
            Pending::Timer { wake_at } => {
                if self.now + 1e-6 >= wake_at {
                    if self.phase == Phase::Post {
                        let index = self.post_index;
                        return self.request_condition(Purpose::Post, index);
                    }
                    let step = self.step()?;
                    match step.action {
                        Action::Launch => self.perform_action(),
                        Action::Wait => self.request_condition(Purpose::Wait, 0),
                        Action::Assert => self.request_condition(Purpose::Assert, 0),
                        Action::Branch => self.request_condition(Purpose::Branch, 0),
                        Action::SetVariable | Action::Compensate => self.after_preconditions(),
                        Action::End => self.begin_step(self.step_index),
                        _ => {
                            if step.target.is_some() {
                                self.begin_resolve()
                            } else {
                                self.after_preconditions()
                            }
                        }
                    }
                } else {
                    let step_id = self.step().ok().map(|step| step.id);
                    Ok(self.output(Directive::AwaitTimer {
                        step_id,
                        wake_at_mono_ms: wake_at,
                        reason: "wait".into(),
                    }))
                }
            }
            Pending::Condition {
                step_id,
                condition_id,
                purpose,
                deadline,
                round,
            } => {
                if self.now + 1e-6 >= deadline {
                    self.condition_timeout(purpose, round)
                } else {
                    let condition = self.condition_at(
                        purpose,
                        if purpose == Purpose::Post {
                            self.post_index
                        } else {
                            self.pre_index
                        },
                    )?;
                    Ok(self.output(Directive::AwaitCondition {
                        step_id,
                        attempt_id: self.attempt_id.clone(),
                        condition_id,
                        condition: serde_json::to_value(&condition).unwrap_or(Value::Null),
                        purpose: purpose.as_str().to_string(),
                        deadline_mono_ms: deadline,
                        poll_after_ms: self.backoff(round, 50.0),
                    }))
                }
            }
            _ => Err(err(
                "INVALID_STATE",
                "tick is not valid in the current state",
            )),
        }
    }
}
