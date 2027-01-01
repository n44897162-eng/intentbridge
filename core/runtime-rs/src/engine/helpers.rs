//! Parameter redaction, template interpolation, and internal engine helpers.

use super::state::Engine;
use super::types::{err, BridgeError, Directive, EngineState, StepOutput, ENGINE_PROTOCOL_VERSION};
use crate::events::make_event;
use crate::ir::{parse_origin, secret_ref, template_refs, Condition, Flow, Step};
use serde_json::{json, Map, Value};

fn sensitive_key(key: &str) -> bool {
    let lower = key.to_lowercase();
    let tokens: Vec<&str> = lower
        .split(|character: char| !character.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect();
    if tokens
        .iter()
        .any(|token| *token == "apikey" || *token == "pin")
    {
        return true;
    }
    if tokens.windows(2).any(|pair| pair == ["api", "key"]) {
        return true;
    }
    [
        "password",
        "passwd",
        "secret",
        "token",
        "otp",
        "card",
        "cvv",
        "credential",
    ]
    .iter()
    .any(|needle| tokens.iter().any(|token| token.contains(needle)))
}

pub fn preview_params(value: &Value) -> Value {
    preview_params_with_secrets(value, &[])
}

/// Redacts secret-keyed fields and any occurrence of known sensitive variable
/// values. Templates are resolved before execution, so this must run on the
/// resolved parameters used for the event log/UI preview.
pub fn preview_params_with_secrets(value: &Value, secrets: &[String]) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, item) in map {
                if sensitive_key(key) {
                    if let Value::String(text) = item {
                        if secret_ref(text).is_some() {
                            out.insert(key.clone(), item.clone());
                            continue;
                        }
                    }
                    out.insert(key.clone(), json!("«redacted»"));
                } else {
                    out.insert(key.clone(), preview_params_with_secrets(item, secrets));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| preview_params_with_secrets(item, secrets))
                .collect(),
        ),
        Value::String(text) => {
            if secret_ref(text).is_some() {
                Value::String(text.clone())
            } else if secrets
                .iter()
                .any(|secret| !secret.is_empty() && text.contains(secret.as_str()))
            {
                Value::String("«redacted»".into())
            } else if text.chars().count() > 200 {
                Value::String(format!("{}…", text.chars().take(200).collect::<String>()))
            } else {
                Value::String(text.clone())
            }
        }
        other => other.clone(),
    }
}

impl Engine {
    pub(super) fn flow(&self) -> Result<Flow, BridgeError> {
        self.flow
            .clone()
            .ok_or_else(|| err("INVALID_STATE", "no flow loaded"))
    }

    pub(super) fn wall(&self) -> i64 {
        self.wall_base_ms + (self.now - self.started_mono).round() as i64
    }

    pub(super) fn emit(
        &mut self,
        event_type: &str,
        step_id: Option<String>,
        attempt_id: Option<String>,
        payload: Value,
    ) {
        self.seq += 1;
        let event = make_event(
            &self.run_id,
            self.seq,
            self.now,
            self.wall(),
            step_id.as_deref(),
            attempt_id.as_deref(),
            event_type,
            payload,
        );
        self.events.push(event.clone());
        self.pending_events.push(event);
    }

    pub(super) fn set_state(&mut self, to: EngineState) {
        if self.state == to {
            return;
        }
        let from = self.state.as_str().to_string();
        self.emit(
            "StateChanged",
            None,
            None,
            json!({ "from": from, "to": to.as_str() }),
        );
        self.state = to;
    }

    pub(super) fn output(&mut self, directive: Directive) -> StepOutput {
        self.last_directive = Some(directive.clone());
        StepOutput {
            schema_version: ENGINE_PROTOCOL_VERSION.to_string(),
            state: self.state,
            events: std::mem::take(&mut self.pending_events),
            directive,
        }
    }

    pub(super) fn now_from(&mut self, now: f64) -> Result<f64, BridgeError> {
        if !now.is_finite() {
            return Err(err("INVALID_STATE", "now_mono_ms must be finite"));
        }
        if now + 1e-6 < self.last_now {
            return Err(err("INVALID_STATE", "now_mono_ms moved backwards"));
        }
        self.now = now;
        self.last_now = now;
        Ok(now)
    }

    pub(super) fn step(&self) -> Result<Step, BridgeError> {
        let flow = self.flow()?;
        flow.steps
            .get(self.step_index)
            .cloned()
            .ok_or_else(|| err("INVALID_STATE", "no current step"))
    }

    pub(super) fn permission_ok(&self, step: &Step) -> bool {
        let Ok(flow) = self.flow() else { return false };
        step.action
            .required_permissions()
            .iter()
            .all(|permission| flow.permissions.iter().any(|item| item == permission))
    }

    pub(super) fn risk(&self, step: &Step) -> String {
        step.risk.clone().unwrap_or_else(|| "normal".into())
    }

    pub(super) fn approval_required(&self, step: &Step) -> bool {
        let risk = self.risk(step);
        risk != "normal"
            && self
                .config
                .require_approval_for
                .iter()
                .any(|item| item == &risk)
    }

    pub(super) fn idempotency_key(&self, step: &Step) -> Option<String> {
        step.retry
            .as_ref()
            .and_then(|retry| retry.idempotency_key.clone())
    }

    pub(super) fn max_attempts(&self, step: &Step) -> u32 {
        let default_attempts = self.config.max_retries + 1;
        let configured = step
            .retry
            .as_ref()
            .and_then(|retry| retry.max_attempts)
            .unwrap_or(default_attempts as u64) as u32;
        configured.min(default_attempts).max(1)
    }

    pub(super) fn retryable_failure(&self, step: &Step, error: &BridgeError) -> bool {
        if error.code == "OUTCOME_UNKNOWN" || error.code == "APP_SCOPE_VIOLATION" {
            return false;
        }
        if error.retryable == Some(false) {
            return false;
        }
        if step.action.is_read_only() {
            return true;
        }
        self.idempotency_key(step).is_some()
    }

    pub(super) fn backoff(&self, round: u32, base: f64) -> f64 {
        let exponential = base * 2f64.powi(round.min(6) as i32);
        let capped = exponential.min(self.config.retry_max_backoff_ms.max(base));
        let hash = crate::events::event_id(&self.run_id, self.seq + 1 + round as u64);
        let noise =
            (hash.bytes().fold(0u32, |acc, b| acc.wrapping_add(b as u32)) % 100) as f64 / 100.0;
        let jitter = 1.0 + noise * self.config.retry_jitter_ratio;
        (capped * jitter).round()
    }

    pub(super) fn run_id_short(&self) -> String {
        self.run_id.chars().take(8).collect()
    }

    pub(super) fn scope_matches(&self, observed: Option<&str>) -> bool {
        let Some(observed) = observed else {
            return true;
        };
        let Ok(flow) = self.flow() else { return false };
        let expected = flow
            .app_scope
            .value
            .trim()
            .trim_end_matches('/')
            .to_lowercase();
        let observed = observed.trim().trim_end_matches('/').to_lowercase();
        if observed.is_empty() {
            return true;
        }
        match flow.platform.as_str() {
            "web" => match (parse_origin(&observed), parse_origin(&expected)) {
                (Some(a), Some(b)) => a == b,
                _ => observed == expected,
            },
            _ => observed == expected,
        }
    }

    pub(super) fn target_label(&self) -> Option<String> {
        self.resolved.as_ref().and_then(|resolved| {
            self.last_ranking
                .iter()
                .find(|item| item.candidate.candidate_id == resolved.candidate_id)
                .and_then(|item| {
                    item.candidate
                        .semantic
                        .as_ref()
                        .and_then(|semantic| semantic.name.clone())
                        .or_else(|| item.candidate.text.clone())
                })
        })
    }

    pub(super) fn resolve_text(&self, text: &str) -> Result<String, BridgeError> {
        match self.resolve_value(&Value::String(text.to_string()))? {
            Value::String(value) => Ok(value),
            other => Ok(other.to_string()),
        }
    }

    /// Conditions may reference variables (e.g. expected text). Interpolation is
    /// done by the engine so every platform compares the same resolved value.
    pub(super) fn resolve_condition(
        &self,
        mut condition: Condition,
    ) -> Result<Condition, BridgeError> {
        match &mut condition {
            Condition::TextMatches { matcher, .. } => {
                matcher.value = self.resolve_text(&matcher.value)?;
            }
            Condition::VariableCompare {
                value: Value::String(text),
                ..
            } => {
                *text = self.resolve_text(text)?;
            }
            Condition::UrlMatches { pattern, .. } => {
                *pattern = self.resolve_text(pattern)?;
            }
            Condition::AppInForeground { value } => {
                *value = self.resolve_text(value)?;
            }
            _ => {}
        }
        Ok(condition)
    }

    pub(super) fn resolve_value(&self, value: &Value) -> Result<Value, BridgeError> {
        match value {
            Value::String(text) => {
                if secret_ref(text).is_some() {
                    return Ok(value.clone());
                }
                let refs = template_refs(text);
                if refs.is_empty() {
                    return Ok(value.clone());
                }
                let mut output = text.clone();
                for name in refs {
                    let Some(replacement) = self.variables.get(&name) else {
                        return Err(err("INVALID_IR", "template references a missing variable")
                            .with_detail(json!({ "variable": name })));
                    };
                    let replacement = match replacement {
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    };
                    output = output.replace(&format!("${{{name}}}"), &replacement);
                }
                Ok(Value::String(output))
            }
            Value::Array(items) => Ok(Value::Array(
                items
                    .iter()
                    .map(|item| self.resolve_value(item))
                    .collect::<Result<Vec<_>, _>>()?,
            )),
            Value::Object(map) => {
                let mut out = Map::new();
                for (key, item) in map {
                    out.insert(key.clone(), self.resolve_value(item)?);
                }
                Ok(Value::Object(out))
            }
            other => Ok(other.clone()),
        }
    }
}
