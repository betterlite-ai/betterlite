#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, RwLock};

use axum::body::{Bytes, to_bytes};
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::{CallbackRegistry, Registration};
use serde::Deserialize;
use serde::de::DeserializeOwned;

use super::{build, ingest};
use crate::auth::auth_identity::AuthContext;
use crate::auth::auth_key_lookup::tests::master_caller;
use crate::auth::route_match::{CALLBACK_LOGS_PATH, admit};
use crate::routes::tests::{empty_config, state_for};
use crate::server::logging_start::tests::SuccessCounter;
use betterlite_server_ops::callback_replay::replayer::CallbackReplayer;

#[derive(Debug, Deserialize)]
struct Reply {
    processed: usize,
    failed: usize,
    failures: Vec<Failure>,
}

#[derive(Debug, Deserialize)]
struct Failure {
    index: usize,
    error: String,
}

#[derive(Debug, Deserialize)]
struct Detail {
    detail: String,
}

#[derive(Debug, Deserialize)]
struct Validation {
    detail: Vec<Issue>,
}

#[derive(Debug, Deserialize)]
struct Issue {
    #[serde(rename = "type")]
    kind: String,
    loc: Vec<String>,
    msg: String,
}

fn principal(subject: &str, source_key: SourceKey) -> Principal {
    Principal {
        principal_type: PrincipalType::Human,
        subject: subject.to_owned(),
        issuer: None,
        audience: Vec::new(),
        user: None,
        organization: None,
        teams: Vec::new(),
        project: None,
        end_user: None,
        roles: Vec::new(),
        scopes: Vec::new(),
        auth_method: AuthMethod::ApiKey,
        credential_ref: CredentialRef::default(),
        network: NetworkContext::default(),
        source_key,
    }
}

fn viewer_caller() -> AuthContext {
    let fields = BTreeMap::from([
        ("user_id".to_owned(), JsonData::String("viewer".to_owned())),
        (
            "user_role".to_owned(),
            JsonData::String("proxy_admin_viewer".to_owned()),
        ),
    ]);
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    AuthContext {
        principal: principal("viewer", SourceKey(Some(key))),
    }
}

fn replayer(registry: CallbackRegistry) -> Arc<CallbackReplayer> {
    let shared = Arc::new(RwLock::new(registry));
    Arc::new(build::replayer(&state_for(&empty_config()), shared).unwrap())
}

async fn reply(caller: Option<AuthContext>, body: &str) -> (StatusCode, Bytes) {
    reply_through(replayer(CallbackRegistry::new(100)), caller, body).await
}

async fn reply_through(
    target: Arc<CallbackReplayer>,
    caller: Option<AuthContext>,
    body: &str,
) -> (StatusCode, Bytes) {
    let response = Box::pin(ingest(
        State(Some(target)),
        caller.map(Extension),
        Bytes::from(body.to_owned()),
    ))
    .await;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, bytes)
}

fn decode<T>(bytes: &Bytes) -> T
where
    T: DeserializeOwned,
{
    serde_json::from_slice(bytes).unwrap()
}

#[test]
fn the_logs_path_passes_the_route_match_gate() {
    admit(CALLBACK_LOGS_PATH, "POST").unwrap();
    let rejected = admit("/not-recognized", "POST").unwrap_err();
    assert_eq!(rejected.to_string(), "route not recognized");
}

#[tokio::test]
async fn a_missing_caller_is_unauthenticated() {
    let (status, _body) = reply(None, r#"{"records":[]}"#).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn an_admin_viewer_is_forbidden_with_the_admin_only_detail() {
    let (status, bytes) = reply(
        Some(viewer_caller()),
        r#"{"records":[{"status":"success","standard_logging_payload":{}}]}"#,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let body: Detail = decode(&bytes);
    assert_eq!(
        body.detail,
        "/v1/rust_control_plane/logs is admin-only (proxy admin key required)."
    );
}

#[tokio::test]
async fn a_malformed_body_is_a_validation_error_before_the_role_check() {
    let (status, bytes) = reply(Some(viewer_caller()), "not json").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let body: Validation = decode(&bytes);
    assert_eq!(body.detail[0].kind, "json_invalid");
    assert_eq!(body.detail[0].loc, ["body"]);
    assert_eq!(body.detail[0].msg, "the request body is not valid JSON");
}

#[tokio::test]
async fn an_unknown_status_names_the_record_field() {
    let (status, bytes) = reply(
        Some(master_caller()),
        r#"{"records":[{"status":"other","standard_logging_payload":{}}]}"#,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let body: Validation = decode(&bytes);
    assert_eq!(body.detail[0].kind, "literal_error");
    assert_eq!(body.detail[0].loc, ["body"]);
    assert_eq!(
        body.detail[0].msg,
        "record 0: status Input should be 'success' or 'failure'"
    );
}

#[tokio::test]
async fn a_batch_over_the_cap_is_rejected() {
    let records: Vec<String> = (0_i32..1001_i32)
        .map(|index| {
            format!(
                r#"{{"status":"success","standard_logging_payload":{{"id":"record-{index}"}}}}"#
            )
        })
        .collect();
    let request = format!(r#"{{"records":[{}]}}"#, records.join(","));
    let (status, bytes) = reply(Some(master_caller()), &request).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let body: Validation = decode(&bytes);
    assert_eq!(body.detail[0].kind, "too_long");
    assert_eq!(body.detail[0].loc, ["body"]);
    assert_eq!(
        body.detail[0].msg,
        "the batch holds 1001 records, over the 1000-record limit"
    );
}

#[tokio::test]
async fn an_empty_batch_replays_to_zero_counts() {
    let (status, bytes) = reply(Some(master_caller()), r#"{"records":[]}"#).await;
    assert_eq!(status, StatusCode::OK);
    let body: Reply = decode(&bytes);
    assert_eq!(body.processed, 0);
    assert_eq!(body.failed, 0);
    assert!(body.failures.is_empty());
}

#[tokio::test]
async fn success_and_failure_records_are_both_processed() {
    let request = r#"{"records":[
        {"status":"success","standard_logging_payload":{"id":"chatcmpl-1","model":"gpt-4","call_type":"acompletion","startTime":1700000000,"endTime":1700000001,"prompt_tokens":3,"completion_tokens":4,"total_tokens":7,"response_cost":0.5}},
        {"status":"failure","standard_logging_payload":{"id":"chatcmpl-2","model":"gpt-4","startTime":1700000000,"endTime":1700000001},"error":"provider exploded"}
    ]}"#;
    let (status, bytes) = reply(Some(master_caller()), request).await;
    assert_eq!(status, StatusCode::OK);
    let body: Reply = decode(&bytes);
    assert_eq!(body.processed, 2);
    assert_eq!(body.failed, 0);
}

#[tokio::test]
async fn a_failing_middle_record_keeps_the_batch_going() {
    let request = r#"{"records":[
        {"status":"success","standard_logging_payload":{"id":"first","model":"gpt-4","startTime":1700000000,"endTime":1700000001}},
        {"status":"success","standard_logging_payload":{"id":"second","model":"gpt-4","startTime":253402300800}},
        {"status":"failure","standard_logging_payload":{"id":"third","model":"gpt-4","startTime":1700000000,"endTime":1700000001}}
    ]}"#;
    let (status, bytes) = reply(Some(master_caller()), request).await;
    assert_eq!(status, StatusCode::OK);
    let body: Reply = decode(&bytes);
    assert_eq!(body.processed, 2);
    assert_eq!(body.failed, 1);
    assert_eq!(body.failures[0].index, 1);
    assert_eq!(body.failures[0].error, "year 10000 is out of range");
}

#[tokio::test]
async fn db_override_turn_off_message_logging_replay() {
    let server = state_for(&empty_config());
    let payload = build::payload_config(&server).unwrap();
    assert!(Arc::ptr_eq(&payload.redactor, &server.redactor));
    assert!(!payload.privacy.current().turn_off_message_logging);
    server
        .shared
        .config_sync
        .runtime_overrides
        .set("turn_off_message_logging", JsonValue::Bool(true));
    assert!(
        payload.privacy.current().turn_off_message_logging,
        "the next replayed callback redacts its messages"
    );
}

#[tokio::test]
async fn replay_reaches_registered_callbacks() {
    let counter = Arc::new(SuccessCounter::default());
    let mut registry = CallbackRegistry::new(100);
    let registration = SuccessCounter::register(&counter, &mut registry, CallbackList::Success);
    assert_eq!(registration, Registration::Registered);
    let request = r#"{"records":[{"status":"success","standard_logging_payload":{"id":"chatcmpl-1","model":"gpt-4","call_type":"acompletion","startTime":1700000000,"endTime":1700000001}}]}"#;
    let (status, bytes) = reply_through(replayer(registry), Some(master_caller()), request).await;
    assert_eq!(status, StatusCode::OK);
    let body: Reply = decode(&bytes);
    assert_eq!(body.processed, 1);
    assert_eq!(counter.successes.load(Ordering::SeqCst), 1);
}
