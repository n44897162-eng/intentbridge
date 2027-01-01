//! Pause, outcome handling, failure/compensation, terminal transitions, and crash recovery.

use super::state::Engine;
use super::types::{
    err, BridgeError, CompensationContext, Directive, EngineState, Pending, RecoveredRun,
    StepOutput,
};
use crate::events::{validate_event_sequence, RunEvent};
use serde_json::{json, Value};

impl Engine {
    pub(super) fn pause_for_scope(&mut self, observed: Option<&str>) -> StepOutput {
        let expected = self
            .flow
            .as_ref()
            .map(|flow| flow.app_scope.value.clone())
            .unwrap_or_default();
        let error = err(
            "APP_SCOPE_VIOLATION",
            "foreground app left the flow app scope",
        )
        .with_detail(json!({ "expected_scope": expected, "observed_scope": observed }));
        self.emit(
            "RunPaused",
            None,
            None,
            json!({ "reason": "app_scope_violation" }),
        );
        self.set_state(EngineState::PausedForRecovery);
        self.resume_directive = self.last_directive.clone();
        self.pause_resume_pending = Some(self.pending.clone());
        self.pending = Pending::Recovery {
            reason: "app_scope_violation".into(),
            options: vec!["resume".into(), "stop".into()],
        };
        self.recovery_step = Some(self.step_index);
        self.output(Directive::AwaitRecovery {
            step_id: Some(self.step().map(|step| step.id).unwrap_or_default()),
            reason: "app_scope_violation".into(),
            options: vec!["resume".into(), "stop".into()],
            error: Some(error),
        })
    }

    pub(super) fn pause_outcome(
        &mut self,
        error: BridgeError,
        last_known: &str,
    ) -> Result<StepOutput, BridgeError> {
        let step = self.step()?;
        self.emit(
            "RunPaused",
            Some(step.id.clone()),
            Some(self.attempt_id.clone()),
            json!({ "reason": "outcome_unknown", "error": error }),
        );
        self.set_state(EngineState::PausedForOutcome);
        self.pending = Pending::Outcome {
            step_id: step.id.clone(),
            attempt_id: self.attempt_id.clone(),
        };
        Ok(self.output(Directive::AwaitOutcomeDecision {
            step_id: step.id,
            attempt_id: self.attempt_id.clone(),
            error,
            last_known_state: last_known.to_string(),
        }))
    }

    pub(super) fn jump_to_compensation(
        &mut self,
        step_id: &str,
        finish_error: Option<BridgeError>,
    ) -> Result<StepOutput, BridgeError> {
        if self.compensation.is_some() {
            return Err(err("UNSAFE_FLOW", "nested compensation is not supported"));
        }
        let flow = self.flow()?;
        let index = flow
            .steps
            .iter()
            .position(|step| step.id == step_id)
            .ok_or_else(|| err("INVALID_IR", "compensation step does not exist"))?;
        let source = self.step()?.id;
        self.compensation = Some(CompensationContext {
            resume_index: if finish_error.is_some() {
                None
            } else {
                Some(self.step_index + 1)
            },
            finish_error,
            source_step: source,
        });
        self.begin_step(index)
    }

    pub(super) fn fail_step(&mut self, error: BridgeError) -> Result<StepOutput, BridgeError> {
        let step = self.step()?;
        self.last_error = Some(error.clone());
        self.emit(
            "StepFailed",
            Some(step.id.clone()),
            Some(self.attempt_id.clone()).filter(|id| !id.is_empty()),
            json!({ "error": error, "attempt": self.attempt }),
        );
        match step
            .on_failure
            .as_ref()
            .map(|value| value.mode().to_string())
        {
            Some(mode) if mode == "ask-user" => {
                let mut options = vec!["skip".to_string(), "stop".to_string()];
                if self.attempt < self.max_attempts(&step) && self.retryable_failure(&step, &error)
                {
                    options.insert(0, "retry".to_string());
                }
                if step.compensation_step_id.is_some() {
                    options.push("compensate".to_string());
                }
                self.emit(
                    "RunPaused",
                    Some(step.id.clone()),
                    None,
                    json!({ "reason": "step_failed" }),
                );
                self.set_state(EngineState::PausedForRecovery);
                self.pending = Pending::Recovery {
                    reason: "step_failed".into(),
                    options: options.clone(),
                };
                self.recovery_step = Some(self.step_index);
                Ok(self.output(Directive::AwaitRecovery {
                    step_id: Some(step.id),
                    reason: "step_failed".into(),
                    options,
                    error: Some(error),
                }))
            }
            Some(mode) if mode == "goto-step" => {
                if let Some(target) = step.on_failure.as_ref().and_then(|value| value.goto()) {
                    self.jump_to_step(target)
                } else {
                    self.finish_failed(error)
                }
            }
            _ => self.finish_failed(error),
        }
    }

    pub(super) fn finish_succeeded(&mut self) -> Result<StepOutput, BridgeError> {
        self.set_state(EngineState::Succeeded);
        self.emit("RunFinished", None, None, json!({ "status": "succeeded" }));
        self.pending = Pending::Finished;
        self.finished_output = true;
        Ok(self.output(Directive::Finished {
            status: "succeeded".into(),
            error: None,
        }))
    }

    pub(super) fn finish_failed(&mut self, error: BridgeError) -> Result<StepOutput, BridgeError> {
        self.set_state(EngineState::Failed);
        self.emit(
            "RunFinished",
            None,
            None,
            json!({
                "status": "failed",
                "error": error,
                "may_have_side_effects": self.side_effect_pending,
            }),
        );
        self.pending = Pending::Finished;
        self.finished_output = true;
        Ok(self.output(Directive::Finished {
            status: "failed".into(),
            error: Some(error),
        }))
    }

    pub(super) fn finish_cancelled(&mut self, reason: &str) -> Result<StepOutput, BridgeError> {
        self.set_state(EngineState::Cancelled);
        self.emit(
            "RunCancelled",
            None,
            None,
            json!({
                "reason": reason,
                "attempted_writes": self.attempted_writes,
                "confirmed_writes": self.confirmed_writes,
                "may_have_side_effects": self.side_effect_pending,
            }),
        );
        self.emit(
            "RunFinished",
            None,
            None,
            json!({ "status": "cancelled", "may_have_side_effects": self.side_effect_pending }),
        );
        self.pending = Pending::Finished;
        self.finished_output = true;
        Ok(self.output(Directive::Finished {
            status: "cancelled".into(),
            error: None,
        }))
    }

    pub fn recover(events: &[RunEvent]) -> Result<RecoveredRun, Vec<String>> {
        let mut errors = Vec::new();
        if events.is_empty() {
            return Err(vec!["event log is empty".into()]);
        }
        let run_id = events[0].run_id.clone();
        errors.extend(validate_event_sequence(events, &run_id));
        if !errors.is_empty() {
            return Err(errors);
        }
        let mut state = EngineState::Running;
        let mut terminated = false;
        let mut last_step_id: Option<String> = None;
        let mut may_have_side_effects = false;
        let mut final_state: Option<EngineState> = None;
        for event in events {
            if let Some(step_id) = &event.step_id {
                last_step_id = Some(step_id.clone());
            }
            match event.event_type.as_str() {
                "StateChanged" => {
                    if let Some(to) = event.payload.get("to").and_then(Value::as_str) {
                        state = match to {
                            "DRAFT" => EngineState::Draft,
                            "VALIDATED" => EngineState::Validated,
                            "ARMED" => EngineState::Armed,
                            "RUNNING" => EngineState::Running,
                            "WAITING_CONDITION" => EngineState::WaitingCondition,
                            "PAUSED_FOR_APPROVAL" => EngineState::PausedForApproval,
                            "PAUSED_FOR_DISAMBIGUATION" => EngineState::PausedForDisambiguation,
                            "PAUSED_FOR_OUTCOME" => EngineState::PausedForOutcome,
                            "PAUSED_FOR_RECOVERY" => EngineState::PausedForRecovery,
                            "SUCCEEDED" => EngineState::Succeeded,
                            "FAILED" => EngineState::Failed,
                            "CANCELLED" => EngineState::Cancelled,
                            "OUTCOME_UNKNOWN" => EngineState::OutcomeUnknown,
                            _ => state,
                        };
                    }
                }
                "ActionAttempted" => {
                    let action = event
                        .payload
                        .get("action")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if matches!(action, "click" | "input" | "select" | "scroll" | "launch") {
                        may_have_side_effects = true;
                    }
                }
                "RunFinished" => {
                    terminated = true;
                    final_state = Some(match event.payload.get("status").and_then(Value::as_str) {
                        Some("succeeded") => EngineState::Succeeded,
                        Some("failed") => EngineState::Failed,
                        Some("cancelled") => EngineState::Cancelled,
                        _ => EngineState::OutcomeUnknown,
                    });
                }
                _ => {}
            }
        }
        let resulting_state = final_state.unwrap_or(if terminated {
            state
        } else {
            EngineState::OutcomeUnknown
        });
        Ok(RecoveredRun {
            run_id,
            state: resulting_state,
            last_event_seq: events.last().map(|event| event.seq).unwrap_or(0),
            last_step_id,
            terminated,
            may_have_side_effects,
            errors,
        })
    }
}
