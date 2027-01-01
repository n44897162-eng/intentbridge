//! Deterministic execution state machine.
//!
//! Invariants:
//! * No real clocks, RNG or threads. Time and observations are injected.
//! * Only ARMED flows can start; validated IR is mandatory.
//! * External writes are never retried unless the step declares idempotency.
//! * An action call is not success: postconditions decide.
//! * A write with an unobservable result pauses as OUTCOME_UNKNOWN.
//! * Every transition and observation is appended to the event log.

mod helpers;
mod matching;
mod recovery;
mod state;
mod step;
mod submit;
mod types;

pub use helpers::{preview_params, preview_params_with_secrets};
pub use state::Engine;
pub use types::{
    ApprovalSummary, BridgeError, Directive, EngineConfig, EngineInput, EngineState, RecoveredRun,
    ResolvedTarget, StartOptions, StepOutput, TargetPolicy, ENGINE_PROTOCOL_VERSION,
};
