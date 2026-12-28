//! Validation parity regressions (F-003/F-005/F-006/F-029).

use ib_runtime::ir::{validate_flow, Flow, ValidationLimits};
use serde_json::{json, Value};

const WEB: &str = include_str!("../../../fixtures/flows/web-basic.flow.json");
const WINDOWS: &str = include_str!("../../../fixtures/flows/windows-basic.flow.json");
const ANDROID: &str = include_str!("../../../fixtures/flows/android-basic.flow.json");

fn golden(source: &str) -> Value {
    serde_json::from_str(source).expect("flow json")
}

fn rules(value: &Value) -> Vec<String> {
    let flow: Flow = serde_json::from_value(value.clone()).expect("flow decode");
    validate_flow(&flow, false, &ValidationLimits::default())
        .into_iter()
        .map(|issue| issue.rule)
        .collect()
}

#[test]
fn rejects_loopback_lookalike_origins() {
    for origin in ["http://localhost.evil.com", "http://127.0.0.1.evil.com"] {
        let mut flow = golden(WEB);
        flow["app_scope"] = json!({ "kind": "web-origin", "value": origin });
        flow["steps"][0]["params"]["app_id"] = json!(origin);
        flow["steps"][0]["params"]["url"] = json!(format!("{origin}/"));
        let found = rules(&flow);
        assert!(
            found.iter().any(|rule| rule == "app-scope.insecure-origin"),
            "{origin}: {found:?}"
        );
    }
}

#[test]
fn accepts_real_loopback_origin() {
    let found = rules(&golden(WEB));
    assert!(
        !found.iter().any(|rule| rule == "app-scope.insecure-origin"),
        "{found:?}"
    );
}

#[test]
fn rejects_launch_origin_and_app_id_mismatch() {
    let mut origin = golden(WEB);
    origin["steps"][0]["params"]["url"] = json!("https://evil.example/");
    assert!(rules(&origin)
        .iter()
        .any(|rule| rule == "step.launch-origin-mismatch"));

    let mut app_id = golden(WEB);
    app_id["steps"][0]["params"]["app_id"] = json!("https://evil.example");
    assert!(rules(&app_id)
        .iter()
        .any(|rule| rule == "step.launch-app-id-mismatch"));
}

#[test]
fn rejects_windows_and_android_launch_app_id_mismatch() {
    let mut windows = golden(WINDOWS);
    windows["steps"][0]["params"]["app_id"] = json!("evil.exe");
    assert!(rules(&windows)
        .iter()
        .any(|rule| rule == "step.launch-app-id-mismatch"));

    let mut android = golden(ANDROID);
    android["steps"][0]["params"]["app_id"] = json!("com.evil.app");
    assert!(rules(&android)
        .iter()
        .any(|rule| rule == "step.launch-app-id-mismatch"));
}

#[test]
fn merges_defaults_evidence_policy_and_secret_inputs() {
    let mut sensitive = golden(WEB);
    sensitive["defaults"] = json!({ "evidence_policy": { "mask_text": false } });
    sensitive["steps"][2]["risk"] = json!("sensitive");
    assert!(rules(&sensitive)
        .iter()
        .any(|rule| rule == "step.evidence-leaks-sensitive"));

    let mut secret_input = golden(WEB);
    secret_input["defaults"] = json!({ "evidence_policy": { "mask_text": false } });
    secret_input["steps"][1]["params"]["value"] = json!("secret://bank-pin");
    assert!(rules(&secret_input)
        .iter()
        .any(|rule| rule == "step.evidence-leaks-sensitive"));
}

#[test]
fn rejects_android_package_starting_with_underscore() {
    let mut android = golden(ANDROID);
    android["app_scope"]["value"] = json!("_com.example.app");
    android["steps"][0]["params"]["app_id"] = json!("_com.example.app");
    assert!(rules(&android)
        .iter()
        .any(|rule| rule == "app-scope.android-package"));
}

#[test]
fn detects_jwt_and_credit_card_plaintext_secrets() {
    let mut jwt = golden(WEB);
    jwt["notes"] = json!("eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.signature1234567890");
    assert!(rules(&jwt)
        .iter()
        .any(|rule| rule == "flow.plaintext-secret"));

    let mut card = golden(WEB);
    card["notes"] = json!("4111111111111111");
    assert!(rules(&card)
        .iter()
        .any(|rule| rule == "flow.plaintext-secret"));
}

#[test]
fn password_hint_covers_pass_and_one_time() {
    for label in ["Passcode", "One-time code"] {
        let mut flow = golden(WEB);
        flow["steps"][1]["target"]["anchors"]["semantic"] = json!({
            "role": "textbox",
            "name": label,
            "test_id": "keyword-input"
        });
        flow["steps"][1]["params"]["value"] = json!("plain-value");
        assert!(
            rules(&flow)
                .iter()
                .any(|rule| rule == "input.plaintext-password"),
            "{label}"
        );
    }
}
