use std::collections::BTreeMap;
use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use secrecy::ExposeSecret;
use tokio::sync::Mutex as AsyncMutex;

use super::{
    FakeGuardrails, FakeReviews, Harness, admin, field, harness_from, held_guardrail, parse,
    request, send, text,
};

const VAULT_REFERENCE: &str = "os.environ/GUARD_VAULT_KEY";
const VAULT_VALUE: &str = "vault-held-secret";

// only the manager holds GUARD_VAULT_KEY, and the live map holds GUARD_FLAG as the text "true"
fn vault_harness() -> Harness {
    let reader = Arc::new(RecordingReader::default());
    let answers = [("GUARD_VAULT_KEY".to_owned(), VAULT_VALUE.to_owned())];
    reader.answers.lock().unwrap().extend(answers);
    let map = BTreeMap::from([("GUARD_FLAG".to_owned(), "true".to_owned())]);
    let hosted = Some(vec!["GUARD_VAULT_KEY".to_owned()]);
    let secrets = live_with_reader(reader, hosted, Arc::new(AsyncMutex::new(map)));
    harness_from(FakeGuardrails::default(), FakeReviews::default(), secrets)
}

fn create_with_key(api_key: &str) -> String {
    format!(
        r#"{{"guardrail":{{"guardrail_name":"vault-ref","litellm_params":{{"guardrail":"bedrock","mode":"pre_call","api_key":"{api_key}"}}}}}}"#
    )
}

#[tokio::test]
async fn reference_create_builds_with_the_manager_value_and_echoes_the_reference() {
    let harness = vault_harness();
    let payload = create_with_key(VAULT_REFERENCE);
    let (status, body) = send(
        harness.router,
        request("POST", "/guardrails", Some(admin()), Some(&payload)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body.contains(VAULT_VALUE), "{body}");
    let parsed = parse(&body);
    let echoed = text(field(field(&parsed, "litellm_params"), "api_key"));
    assert_eq!(echoed, VAULT_REFERENCE);
    let guardrail_id = text(field(&parsed, "guardrail_id"));
    let held = held_guardrail(&harness.runtime, guardrail_id)
        .await
        .unwrap();
    let held_key = held.litellm_params.base.fields.api_key;
    assert_eq!(
        held_key.as_ref().map(ExposeSecret::expose_secret),
        Some(VAULT_VALUE)
    );
}

#[tokio::test]
async fn reference_create_refuses_a_boolean_key_and_keeps_no_row() {
    let harness = vault_harness();
    let payload = create_with_key("os.environ/GUARD_FLAG");
    let (status, body) = send(
        harness.router,
        request("POST", "/guardrails", Some(admin()), Some(&payload)),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(harness.guardrails.created(), 1);
    assert!(harness.guardrails.rows().is_empty());
}
