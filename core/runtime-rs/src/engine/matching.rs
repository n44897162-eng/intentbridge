//! Target resolution, candidate ranking, and disambiguation directives.

use super::state::Engine;
use super::types::{
    err, BridgeError, Directive, EngineState, Pending, Phase, ResolvedTarget, StepOutput,
    TargetPolicy,
};
use crate::conditions::Facts;
use ib_anchor::{rank, Candidate, RankedCandidate};
use serde_json::{json, Value};

impl Engine {
    pub(super) fn begin_resolve(&mut self) -> Result<StepOutput, BridgeError> {
        let step = self.step()?;
        let target = step
            .target
            .clone()
            .ok_or_else(|| err("INVALID_STATE", "resolve requires a target"))?;
        self.phase = Phase::Resolve;
        if self.attempt_id.is_empty() {
            self.attempt_id = format!("{}-s{}", self.run_id_short(), self.step_index);
        }
        let risk = self.risk(&step);
        self.pending = Pending::Resolve {
            step_id: step.id.clone(),
            attempt_id: self.attempt_id.clone(),
        };
        self.set_state(EngineState::Running);
        Ok(self.output(Directive::ResolveTarget {
            step_id: step.id,
            attempt_id: self.attempt_id.clone(),
            target: serde_json::to_value(&target).unwrap_or(Value::Null),
            risk,
        }))
    }

    pub(super) fn on_candidates(
        &mut self,
        step_id: &str,
        attempt_id: &str,
        candidates: Vec<Candidate>,
        facts: Option<Facts>,
    ) -> Result<StepOutput, BridgeError> {
        let step = self.step()?;
        if step.id != step_id || self.attempt_id != attempt_id {
            return Err(err(
                "INVALID_STATE",
                "candidates do not match the pending resolution",
            ));
        }
        if let Some(facts) = &facts {
            if !self.scope_matches(facts.app_scope.as_deref()) {
                return Ok(self.pause_for_scope(facts.app_scope.as_deref()));
            }
        }
        let target = step
            .target
            .clone()
            .ok_or_else(|| err("INVALID_STATE", "no target for resolution"))?;
        let expected_scope = self
            .flow
            .as_ref()
            .map(|flow| flow.app_scope.value.clone())
            .unwrap_or_default();
        let ranking = rank(
            &target,
            &self.config.anchor(),
            Some(&expected_scope),
            &candidates,
        );
        let top: Vec<Value> = ranking
            .ranked
            .iter()
            .take(20)
            .map(|item| {
                json!({
                    "candidate_id": item.candidate.candidate_id,
                    "total": (item.total * 1000.0).round() / 1000.0,
                    "evidence": item.evidence,
                    "eligible": item.eligible,
                    "auto_eligible": item.auto_eligible,
                    "reasons": item.reasons,
                })
            })
            .collect();
        self.emit(
            "CandidatesRanked",
            Some(step.id.clone()),
            Some(attempt_id.to_string()),
            json!({
                "decision": format!("{:?}", ranking.decision),
                "candidates": top,
                "scope": expected_scope,
            }),
        );
        self.last_ranking = ranking.ranked.clone();
        match ranking.decision {
            ib_anchor::Decision::Auto => {
                let best = ranking
                    .ranked
                    .iter()
                    .find(|item| item.auto_eligible)
                    .ok_or_else(|| err("INTERNAL_ERROR", "auto decision without candidate"))?;
                self.resolved = Some(ResolvedTarget {
                    candidate_id: best.candidate.candidate_id.clone(),
                    score: best.total,
                    evidence: best.evidence,
                });
                self.after_resolution()
            }
            ib_anchor::Decision::Confirm(reason) if reason.as_str() == "stale" => {
                if self.now >= self.step_deadline {
                    return self.fail_step(err("STALE_TARGET", "all candidates remained stale"));
                }
                let wake = self.now + self.backoff(0, self.config.retry_backoff_ms);
                self.pending = Pending::Timer { wake_at: wake };
                self.phase = Phase::Resolve;
                self.set_state(EngineState::WaitingCondition);
                Ok(self.output(Directive::AwaitTimer {
                    step_id: Some(step.id),
                    wake_at_mono_ms: wake,
                    reason: "stale_re_resolve".into(),
                }))
            }
            ib_anchor::Decision::Confirm(reason) => {
                let eligible: Vec<RankedCandidate> = ranking
                    .ranked
                    .iter()
                    .filter(|item| item.eligible)
                    .take(20)
                    .cloned()
                    .collect();
                let ids: Vec<String> = eligible
                    .iter()
                    .map(|item| item.candidate.candidate_id.clone())
                    .collect();
                self.pending = Pending::Disambiguation {
                    step_id: step.id.clone(),
                    attempt_id: attempt_id.to_string(),
                    ids,
                };
                self.set_state(EngineState::PausedForDisambiguation);
                self.emit(
                    "RunPaused",
                    Some(step.id.clone()),
                    Some(attempt_id.to_string()),
                    json!({ "reason": "disambiguation", "reasons": [reason.as_str()] }),
                );
                let policy_target = target.confidence.clone().unwrap_or_default();
                Ok(self.output(Directive::AwaitDisambiguation {
                    step_id: step.id,
                    attempt_id: attempt_id.to_string(),
                    reason: reason.as_str().to_string(),
                    candidates: eligible,
                    policy: TargetPolicy {
                        mode: policy_target.mode.unwrap_or_else(|| "balanced".into()),
                        min_score: policy_target
                            .min_score
                            .unwrap_or(self.config.min_auto_score),
                        ambiguity_margin: policy_target
                            .ambiguity_margin
                            .unwrap_or(self.config.ambiguity_margin),
                        visual_only_requires_confirmation: policy_target
                            .visual_only_requires_confirmation
                            .unwrap_or(true),
                    },
                }))
            }
            ib_anchor::Decision::NotFound => {
                if self.now >= self.step_deadline {
                    let all_stale = !candidates.is_empty()
                        && candidates
                            .iter()
                            .all(|candidate| candidate.stale == Some(true));
                    let error = if all_stale {
                        err("STALE_TARGET", "all candidates were stale")
                    } else {
                        err(
                            "TARGET_NOT_FOUND",
                            "no candidate satisfied the evidence threshold",
                        )
                    };
                    return self.fail_step(error);
                }
                let wake = self.now + self.backoff(0, self.config.retry_backoff_ms);
                self.pending = Pending::Timer { wake_at: wake };
                self.phase = Phase::Resolve;
                self.set_state(EngineState::WaitingCondition);
                Ok(self.output(Directive::AwaitTimer {
                    step_id: Some(step.id),
                    wake_at_mono_ms: wake,
                    reason: "resolve_retry".into(),
                }))
            }
        }
    }

    pub(super) fn after_resolution(&mut self) -> Result<StepOutput, BridgeError> {
        self.perform_action()
    }
}
