#![cfg(test)]

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::future::{Future, ready};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_policy::attachment::AttachmentRegistry;
use betterlite_policy::context::PolicyMatchContext;
use betterlite_policy::records::inspection::{
    PolicyGuardrailsResponse, PolicyInfoResponse, PolicyListResponse, PolicyScopeResponse,
    PolicyTestResponse,
};
use betterlite_policy::records::resolution::PolicyResolveResponse;
use betterlite_policy::registry::PolicyRegistry;
use betterlite_policy::validation::PolicyValidator;
use betterlite_policy::validation::lookup::{AliasDatabase, GuardrailRegistry, NoRouter};
use betterlite_policy::validation::types::{PolicyValidationErrorType, PolicyValidationResponse};
use betterlite_policy::values::{Policy, PolicyAttachment, PolicyGuardrails};
use rstest::rstest;
use serde::Deserialize;
use tower::ServiceExt as _;
use tracing::field::{Field, Visit};
use tracing::subscriber::{DefaultGuard, set_default};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::layer::{Context, Layer};

use super::error::{PolicyInspectError, QueryFailure};
use super::request::{decode_match_context, decode_resolve_request, decode_validate_request};
use super::routes::routes;
use super::{PolicyInspectState, PolicySync, PolicySyncError};
use betterlite_server_base::error_body::ModelError;

mod corpus;

#[derive(Debug, thiserror::Error)]
#[error("registry unavailable")]
struct RegistryFailure;

#[derive(Clone)]
struct FakeGuardrails(Vec<String>);

impl GuardrailRegistry for FakeGuardrails {
    type Error = RegistryFailure;

    fn list_guardrail_names(&self) -> Result<Vec<String>, RegistryFailure> {
        Ok(self.0.clone())
    }
}

#[derive(Debug, Clone, Copy)]
struct FakeDatabase;

impl AliasDatabase for FakeDatabase {
    type Error = RegistryFailure;

    fn team_alias_exists(
        &self,
        _team_alias: &str,
    ) -> impl Future<Output = Result<bool, RegistryFailure>> + Send {
        ready(Ok(true))
    }

    fn key_alias_exists(
        &self,
        _key_alias: &str,
    ) -> impl Future<Output = Result<bool, RegistryFailure>> + Send {
        ready(Ok(true))
    }
}

#[derive(Debug, thiserror::Error)]
#[error("sync failed")]
struct SyncFailure;

#[derive(Default)]
struct FakeSync {
    calls: Mutex<Vec<&'static str>>,
    fail_on: Option<&'static str>,
}

impl FakeSync {
    fn call(&self, name: &'static str) -> Result<(), PolicySyncError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(name);
        if self.fail_on == Some(name) {
            return Err(PolicySyncError {
                source: Box::new(SyncFailure),
            });
        }
        Ok(())
    }

    fn calls(&self) -> Vec<&'static str> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl PolicySync for FakeSync {
    async fn sync_policies(&self) -> Result<(), PolicySyncError> {
        self.call("policies")
    }

    async fn sync_attachments(&self) -> Result<(), PolicySyncError> {
        self.call("attachments")
    }
}

fn fake_sync(fail_on: Option<&'static str>) -> Arc<FakeSync> {
    Arc::new(FakeSync {
        calls: Mutex::new(Vec::new()),
        fail_on,
    })
}

fn port(fake: &Arc<FakeSync>) -> Arc<dyn PolicySync> {
    Arc::<FakeSync>::clone(fake)
}

type TestState = PolicyInspectState<FakeGuardrails, FakeDatabase>;

fn build_state(
    policies: PolicyRegistry,
    attachments: AttachmentRegistry,
    database: Option<FakeDatabase>,
    sync: Option<Arc<dyn PolicySync>>,
) -> TestState {
    PolicyInspectState::new(
        Arc::new(Mutex::new(policies)),
        Arc::new(Mutex::new(attachments)),
        PolicyValidator {
            guardrails: FakeGuardrails(texts(&["pii_blocker", "audit"])),
            database,
            router: None::<NoRouter>,
        },
        sync,
    )
}

fn state(policies: PolicyRegistry, attachments: AttachmentRegistry) -> TestState {
    build_state(policies, attachments, Some(FakeDatabase), None)
}

fn texts(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| String::from(*value)).collect()
}

fn policy(add: &[&str]) -> Policy {
    Policy {
        inherit: None,
        description: None,
        guardrails: PolicyGuardrails {
            add: Some(texts(add)),
            remove: None,
        },
        condition: None,
        pipeline: None,
    }
}

fn registry(entries: Vec<(&str, Policy)>) -> PolicyRegistry {
    let mut policies = BTreeMap::new();
    for (name, entry) in entries {
        policies.insert(name.to_owned(), entry);
    }
    PolicyRegistry {
        policies,
        config_policies: BTreeMap::new(),
        sources: BTreeMap::new(),
        policies_by_id: BTreeMap::new(),
        initialized: true,
    }
}

fn attachment(policy_name: &str) -> PolicyAttachment {
    PolicyAttachment {
        policy: policy_name.to_owned(),
        scope: None,
        teams: None,
        keys: None,
        models: None,
        tags: None,
        priority: None,
        default: false,
    }
}

fn attachment_registry(attachments: Vec<PolicyAttachment>) -> AttachmentRegistry {
    AttachmentRegistry {
        attachments,
        config_attachments: Vec::new(),
        initialized: true,
    }
}

async fn send(application: &Router, request: Request<Body>) -> (StatusCode, String) {
    let response = Router::clone(application).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

fn get(path: &str) -> Request<Body> {
    Request::get(path).body(Body::empty()).unwrap()
}

fn post(path: &str, body: &str) -> Request<Body> {
    Request::post(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap()
}

#[derive(Debug, Deserialize)]
struct DetailText {
    detail: String,
}

#[derive(Debug, Deserialize)]
struct DetailIssues {
    detail: Vec<IssueBody>,
}

#[derive(Debug, Deserialize)]
struct IssueBody {
    #[serde(rename = "type")]
    kind: String,
    loc: Vec<LocValue>,
    msg: String,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
enum LocValue {
    Field(String),
    Index(usize),
}

fn detail_text(body: &str) -> String {
    serde_json::from_str::<DetailText>(body).unwrap().detail
}

fn detail_issues(body: &str) -> Vec<IssueBody> {
    serde_json::from_str::<DetailIssues>(body).unwrap().detail
}

fn body_loc(field: &str) -> Vec<LocValue> {
    vec![
        LocValue::Field("body".to_owned()),
        LocValue::Field(field.to_owned()),
    ]
}

type LogEntries = Arc<Mutex<Vec<(Level, String)>>>;

struct MessageVisitor(String);

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

struct Capture(LogEntries);

impl<S: Subscriber> Layer<S> for Capture {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let mut visitor = MessageVisitor(String::new());
        event.record(&mut visitor);
        self.0
            .lock()
            .unwrap()
            .push((*event.metadata().level(), visitor.0));
    }
}

fn capture_logs() -> (LogEntries, DefaultGuard) {
    let entries: LogEntries = Arc::new(Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::registry().with(Capture(Arc::clone(&entries)));
    (entries, set_default(subscriber))
}

fn logged_error(entries: &LogEntries, expected: &str) -> bool {
    entries
        .lock()
        .unwrap()
        .iter()
        .any(|(level, message)| *level == Level::ERROR && message.as_str() == expected)
}

#[tokio::test]
async fn validate_returns_the_validation_response_with_200() {
    let application = routes(state(registry(Vec::new()), AttachmentRegistry::default()));
    let body = r#"{"policies":{"healthcare":{"guardrails":{"add":["pii_blocker"]}}}}"#;
    let (status, text) = send(&application, post("/policy/validate", body)).await;
    assert_eq!(status, StatusCode::OK);
    let response: PolicyValidationResponse = serde_json::from_str(&text).unwrap();
    assert!(response.valid);
    assert!(response.errors.is_empty());
    assert!(response.warnings.is_empty());
}

#[tokio::test]
async fn validate_reports_guardrail_errors_in_the_response() {
    let application = routes(state(registry(Vec::new()), AttachmentRegistry::default()));
    let body = r#"{"policies":{"healthcare":{"guardrails":{"add":["missing"]}}}}"#;
    let (status, text) = send(&application, post("/policy/validate", body)).await;
    assert_eq!(status, StatusCode::OK);
    let response: PolicyValidationResponse = serde_json::from_str(&text).unwrap();
    assert!(!response.valid);
    assert_eq!(response.errors.len(), 1);
    assert_eq!(response.errors[0].policy_name, "healthcare");
    assert_eq!(
        response.errors[0].error_type,
        PolicyValidationErrorType::InvalidGuardrail
    );
    assert_eq!(
        response.errors[0].message,
        "Guardrail 'missing' not found in guardrail registry"
    );
    assert_eq!(response.errors[0].field.as_deref(), Some("guardrails.add"));
    assert_eq!(response.errors[0].value.as_deref(), Some("missing"));
}

#[tokio::test]
async fn validate_reports_invalid_policy_syntax_as_an_error_record() {
    let application = routes(state(registry(Vec::new()), AttachmentRegistry::default()));
    let body = r#"{"policies":{"broken":{"unknown":true}}}"#;
    let (status, text) = send(&application, post("/policy/validate", body)).await;
    assert_eq!(status, StatusCode::OK);
    let response: PolicyValidationResponse = serde_json::from_str(&text).unwrap();
    assert!(!response.valid);
    assert_eq!(
        response.errors[0].error_type,
        PolicyValidationErrorType::InvalidSyntax
    );
    assert!(
        response.errors[0]
            .message
            .starts_with("Failed to parse policy: ")
    );
}

#[tokio::test]
async fn validate_returns_the_result_with_and_without_a_database_handle() {
    let application = routes(state(registry(Vec::new()), AttachmentRegistry::default()));
    let body = r#"{"policies":{"plain":{}}}"#;
    let (status, _text) = send(&application, post("/policy/validate", body)).await;
    assert_eq!(status, StatusCode::OK);
    let without = build_state(
        registry(Vec::new()),
        AttachmentRegistry::default(),
        None,
        None,
    );
    let application_without_database = routes(without);
    let (without_status, _without_text) = send(
        &application_without_database,
        post("/policy/validate", body),
    )
    .await;
    assert_eq!(without_status, StatusCode::OK);
}

#[tokio::test]
async fn validate_answers_422_for_a_missing_policies_field() {
    let application = routes(state(registry(Vec::new()), AttachmentRegistry::default()));
    let (status, text) = send(&application, post("/policy/validate", "{}")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let issues = detail_issues(&text);
    assert_eq!(issues[0].kind, "missing");
    assert_eq!(issues[0].loc, body_loc("policies"));
    assert_eq!(issues[0].msg, "Field required");
}

#[tokio::test]
async fn validate_answers_422_for_an_extra_field() {
    let application = routes(state(registry(Vec::new()), AttachmentRegistry::default()));
    let (status, text) = send(
        &application,
        post("/policy/validate", r#"{"policies":{},"extra":true}"#),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let issues = detail_issues(&text);
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].kind, "extra_forbidden");
    assert_eq!(issues[0].loc, body_loc("extra"));
    assert_eq!(issues[0].msg, "Extra inputs are not permitted");
}

#[rstest]
#[case::blank("")]
#[case::null("null")]
#[tokio::test]
async fn validate_answers_422_for_blank_and_null_bodies(#[case] text: &str) {
    let application = routes(state(registry(Vec::new()), AttachmentRegistry::default()));
    let (status, body) = send(&application, post("/policy/validate", text)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let issues = detail_issues(&body);
    assert_eq!(issues[0].kind, "missing");
    assert_eq!(issues[0].loc, [LocValue::Field("body".to_owned())]);
}

#[tokio::test]
async fn validate_answers_422_for_a_non_object_policies_value() {
    let application = routes(state(registry(Vec::new()), AttachmentRegistry::default()));
    let (status, text) = send(&application, post("/policy/validate", r#"{"policies":[]}"#)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let issues = detail_issues(&text);
    assert_eq!(issues[0].kind, "value_error");
    assert!(issues[0].msg.contains("invalid type"));
}

#[tokio::test]
async fn list_returns_an_empty_result_before_the_engine_starts() {
    let application = routes(state(
        PolicyRegistry::default(),
        AttachmentRegistry::default(),
    ));
    let (status, text) = send(&application, get("/policy/list")).await;
    assert_eq!(status, StatusCode::OK);
    let response: PolicyListResponse = serde_json::from_str(&text).unwrap();
    assert!(response.policies.is_empty());
    assert_eq!(response.total_count, 0);
}

#[tokio::test]
async fn list_returns_litellm_quirky_shape() {
    let mut described = policy(&["pii_blocker", "audit"]);
    described.inherit = Some("baseline".to_owned());
    described.description = Some("base".to_owned());
    let application = routes(state(
        registry(vec![("baseline", policy(&[])), ("healthcare", described)]),
        AttachmentRegistry::default(),
    ));
    let (status, text) = send(&application, get("/policy/list")).await;
    assert_eq!(status, StatusCode::OK);
    let response: PolicyListResponse = serde_json::from_str(&text).unwrap();
    assert_eq!(response.total_count, 0);
    let item = &response.policies["healthcare"];
    assert_eq!(item.inherit.as_deref(), Some("baseline"));
    assert_eq!(item.scope, PolicyScopeResponse::default());
    assert_eq!(item.guardrails, PolicyGuardrailsResponse::default());
    assert_eq!(item.resolved_guardrails, ["audit", "pii_blocker"]);
    assert_eq!(item.inheritance_chain, ["baseline", "healthcare"]);
}

#[tokio::test]
async fn info_answers_404_before_the_engine_starts() {
    let application = routes(state(
        PolicyRegistry::default(),
        AttachmentRegistry::default(),
    ));
    let (status, text) = send(&application, get("/policy/info/healthcare")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        detail_text(&text),
        "Policy engine not initialized. No policies loaded."
    );
}

#[tokio::test]
async fn info_answers_404_for_an_unknown_policy() {
    let application = routes(state(
        registry(vec![("other", policy(&[]))]),
        AttachmentRegistry::default(),
    ));
    let (status, text) = send(&application, get("/policy/info/healthcare")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(detail_text(&text), "Policy 'healthcare' not found");
}

#[tokio::test]
async fn info_returns_the_policy_with_its_own_lists_and_chain() {
    let mut child = policy(&["audit"]);
    child.inherit = Some("baseline".to_owned());
    let policies = registry(vec![
        ("baseline", policy(&["pii_blocker"])),
        ("child", child),
    ]);
    let application = routes(state(policies, AttachmentRegistry::default()));
    let (status, text) = send(&application, get("/policy/info/child")).await;
    assert_eq!(status, StatusCode::OK);
    let response: PolicyInfoResponse = serde_json::from_str(&text).unwrap();
    assert_eq!(response.policy_name, "child");
    assert_eq!(response.inherit.as_deref(), Some("baseline"));
    assert_eq!(response.scope, PolicyScopeResponse::default());
    assert_eq!(response.guardrails.add, ["audit"]);
    assert!(response.guardrails.remove.is_empty());
    assert_eq!(response.resolved_guardrails, ["audit", "pii_blocker"]);
    assert_eq!(response.inheritance_chain, ["baseline", "child"]);
}

#[tokio::test]
async fn returns_the_not_initialized_message_and_all_four_context_keys() {
    let application = routes(state(
        PolicyRegistry::default(),
        AttachmentRegistry::default(),
    ));
    let (status, text) = send(&application, post("/policy/test", "{}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        text,
        concat!(
            r#"{"context":{"team_alias":null,"key_alias":null,"model":null,"tags":null},"#,
            r#""matching_policies":[],"resolved_guardrails":[],"#,
            r#""message":"Policy engine not initialized. No policies loaded."}"#
        )
    );
}

#[tokio::test]
async fn returns_matching_policies_and_sorted_guardrails() {
    let mut scoped = attachment("team");
    scoped.teams = Some(texts(&["team-a"]));
    let application = routes(state(
        registry(vec![
            ("wide", policy(&["zeta"])),
            ("team", policy(&["alpha"])),
        ]),
        attachment_registry(vec![attachment("wide"), scoped]),
    ));
    let body = r#"{"team_alias":"team-a","model":"gpt-4"}"#;
    let (status, text) = send(&application, post("/policy/test", body)).await;
    assert_eq!(status, StatusCode::OK);
    let response: PolicyTestResponse = serde_json::from_str(&text).unwrap();
    assert_eq!(
        response.context,
        PolicyMatchContext {
            team_alias: Some("team-a".to_owned()),
            key_alias: None,
            model: Some("gpt-4".to_owned()),
            tags: None,
        }
    );
    assert_eq!(response.matching_policies, ["wide", "team"]);
    assert_eq!(response.resolved_guardrails, ["alpha", "zeta"]);
    assert_eq!(response.message, None);
}

#[tokio::test]
async fn answers_422_for_an_unknown_context_field() {
    let application = routes(state(registry(Vec::new()), AttachmentRegistry::default()));
    let (status, text) = send(
        &application,
        post("/policy/test", r#"{"team_alias":"team-a","extra":1}"#),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let issues = detail_issues(&text);
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].kind, "extra_forbidden");
    assert_eq!(issues[0].loc, body_loc("extra"));
    assert_eq!(issues[0].msg, "Extra inputs are not permitted");
}

#[tokio::test]
async fn answers_422_for_a_wrong_typed_tags_list() {
    let application = routes(state(registry(Vec::new()), AttachmentRegistry::default()));
    let (status, text) = send(&application, post("/policy/test", r#"{"tags":[1,2]}"#)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let issues = detail_issues(&text);
    assert_eq!(issues[0].kind, "string_type");
    assert_eq!(
        issues[0].loc,
        [
            LocValue::Field("body".to_owned()),
            LocValue::Field("tags".to_owned()),
            LocValue::Index(0),
        ]
    );
    assert_eq!(issues[0].msg, "Input should be a valid string");
}

#[rstest]
#[case::number_alias(
    r#"{"team_alias":5}"#,
    "team_alias",
    "string_type",
    "Input should be a valid string"
)]
#[case::string_tags(
    r#"{"tags":"healthcare"}"#,
    "tags",
    "list_type",
    "Input should be a valid list"
)]
#[tokio::test]
async fn resolve_answers_422_for_a_bad_body_before_database_not_connected(
    #[case] body: &str,
    #[case] field: &str,
    #[case] kind: &str,
    #[case] msg: &str,
    #[values(Some(FakeDatabase), None)] database: Option<FakeDatabase>,
) {
    let shared = build_state(
        registry(Vec::new()),
        AttachmentRegistry::default(),
        database,
        None,
    );
    let application = routes(shared);
    let (status, text) = send(&application, post("/policies/resolve", body)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let issues = detail_issues(&text);
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].kind, kind);
    assert_eq!(issues[0].loc, body_loc(field));
    assert_eq!(issues[0].msg, msg);
}

#[tokio::test]
async fn resolve_answers_422_for_a_bad_force_sync_before_database_not_connected() {
    let application = routes(build_state(
        registry(Vec::new()),
        AttachmentRegistry::default(),
        Some(FakeDatabase),
        None,
    ));
    let (status, text) = send(
        &application,
        post("/policies/resolve?force_sync=maybe", "{}"),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let issues = detail_issues(&text);
    assert_eq!(issues[0].kind, "bool_parsing");
    assert_eq!(issues[0].msg, "not a boolean");
    assert_eq!(
        issues[0].loc,
        [
            LocValue::Field("query".to_owned()),
            LocValue::Field("force_sync".to_owned()),
        ]
    );
}

#[tokio::test]
async fn resolve_answers_500_database_not_connected_without_a_database() {
    let application = routes(state(
        registry(vec![("wide", policy(&["zeta"]))]),
        attachment_registry(vec![attachment("wide")]),
    ));
    let (status, text) = send(&application, post("/policies/resolve", "{}")).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(detail_text(&text), "Database not connected");
}

#[tokio::test]
async fn resolve_does_not_sync_without_force_sync() {
    let fake = fake_sync(None);
    let application = routes(build_state(
        registry(Vec::new()),
        AttachmentRegistry::default(),
        Some(FakeDatabase),
        Some(port(&fake)),
    ));
    let (first_status, _first_text) = send(&application, post("/policies/resolve", "{}")).await;
    assert_eq!(first_status, StatusCode::OK);
    assert!(fake.calls().is_empty());
    let (second_status, _second_text) =
        send(&application, post("/policies/resolve?force_sync=0", "{}")).await;
    assert_eq!(second_status, StatusCode::OK);
    assert!(fake.calls().is_empty());
}

#[tokio::test]
async fn resolve_syncs_policies_then_attachments_when_force_sync_is_true() {
    let fake = fake_sync(None);
    let application = routes(build_state(
        registry(Vec::new()),
        AttachmentRegistry::default(),
        Some(FakeDatabase),
        Some(port(&fake)),
    ));
    let (status, _text) = send(
        &application,
        post("/policies/resolve?force_sync=true", "{}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fake.calls(), ["policies", "attachments"]);
}

#[tokio::test]
async fn resolve_stops_after_a_failed_policy_sync() {
    let fake = fake_sync(Some("policies"));
    let application = routes(build_state(
        registry(Vec::new()),
        AttachmentRegistry::default(),
        Some(FakeDatabase),
        Some(port(&fake)),
    ));
    let (status, text) = send(
        &application,
        post("/policies/resolve?force_sync=true", "{}"),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(detail_text(&text), "sync failed");
    assert_eq!(fake.calls(), ["policies"]);
}

#[tokio::test]
async fn resolve_logs_the_sync_failure_before_answering_500() {
    let (entries, _guard) = capture_logs();
    let fake = fake_sync(Some("policies"));
    let application = routes(build_state(
        registry(Vec::new()),
        AttachmentRegistry::default(),
        Some(FakeDatabase),
        Some(port(&fake)),
    ));
    let (status, _text) = send(
        &application,
        post("/policies/resolve?force_sync=true", "{}"),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(logged_error(
        &entries,
        "Error resolving policies: sync failed"
    ));
}

#[tokio::test]
async fn resolve_answers_500_with_the_attachment_sync_error() {
    let fake = fake_sync(Some("attachments"));
    let application = routes(build_state(
        registry(Vec::new()),
        AttachmentRegistry::default(),
        Some(FakeDatabase),
        Some(port(&fake)),
    ));
    let (status, text) = send(&application, post("/policies/resolve?force_sync=yes", "{}")).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(detail_text(&text), "sync failed");
    assert_eq!(fake.calls(), ["policies", "attachments"]);
}

#[tokio::test]
async fn resolve_returns_matched_policies_and_sorted_guardrails() {
    let fake = fake_sync(None);
    let mut scoped = attachment("team");
    scoped.teams = Some(texts(&["team-a"]));
    let application = routes(build_state(
        registry(vec![
            ("wide", policy(&["zeta"])),
            ("team", policy(&["alpha"])),
        ]),
        attachment_registry(vec![attachment("wide"), scoped]),
        Some(FakeDatabase),
        Some(port(&fake)),
    ));
    let (status, text) = send(
        &application,
        post("/policies/resolve", r#"{"team_alias":"team-a"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let response: PolicyResolveResponse = serde_json::from_str(&text).unwrap();
    assert_eq!(response.effective_guardrails, ["alpha", "zeta"]);
    assert_eq!(response.matched_policies.len(), 2);
    assert_eq!(response.matched_policies[0].policy_name, "wide");
    assert_eq!(response.matched_policies[0].matched_via, "scope:default");
    assert_eq!(response.matched_policies[0].guardrails_added, ["zeta"]);
    assert_eq!(response.matched_policies[1].policy_name, "team");
    assert_eq!(response.matched_policies[1].matched_via, "team:team-a");
    assert_eq!(response.matched_policies[1].guardrails_added, ["alpha"]);
}

#[tokio::test]
async fn resolve_returns_empty_lists_without_matches() {
    let fake = fake_sync(None);
    let application = routes(build_state(
        registry(vec![("wide", policy(&["zeta"]))]),
        AttachmentRegistry::default(),
        Some(FakeDatabase),
        Some(port(&fake)),
    ));
    let (status, text) = send(&application, post("/policies/resolve", "{}")).await;
    assert_eq!(status, StatusCode::OK);
    let response: PolicyResolveResponse = serde_json::from_str(&text).unwrap();
    assert!(response.effective_guardrails.is_empty());
    assert!(response.matched_policies.is_empty());
}

#[tokio::test]
async fn resolve_ignores_unknown_body_fields() {
    let fake = fake_sync(None);
    let application = routes(build_state(
        registry(Vec::new()),
        AttachmentRegistry::default(),
        Some(FakeDatabase),
        Some(port(&fake)),
    ));
    let body = r#"{"model":"gpt-4","extra":1,"nested":{"any":true}}"#;
    let (status, text) = send(&application, post("/policies/resolve", body)).await;
    assert_eq!(status, StatusCode::OK);
    let response: PolicyResolveResponse = serde_json::from_str(&text).unwrap();
    assert!(response.matched_policies.is_empty());
}

#[tokio::test]
async fn validate_logs_the_policy_count_at_debug() {
    let (entries, _guard) = capture_logs();
    let application = routes(state(registry(Vec::new()), AttachmentRegistry::default()));
    let body = r#"{"policies":{"healthcare":{},"other":{}}}"#;
    let (status, _text) = send(&application, post("/policy/validate", body)).await;
    assert_eq!(status, StatusCode::OK);
    let captured = entries.lock().unwrap();
    assert!(captured.iter().any(|(level, message)| {
        *level == Level::DEBUG
            && message.as_str() == "Validating policy configuration with 2 policies"
    }));
    drop(captured);
}

#[test]
fn query_failure_debug_names_the_wrapper() {
    let failure = QueryFailure(ModelError::InvalidFlags(vec!["force_sync"]));
    assert_eq!(format!("{failure:?}"), "QueryFailure");
}

#[test]
fn error_facts_carry_the_exception_class_status_and_message() {
    let facts = PolicyInspectError::DbNotConnected.facts();
    assert_eq!(facts.class_name, "HTTPException");
    assert_eq!(facts.message.as_deref(), Some("Database not connected"));
    assert_eq!(facts.status_code, Some(500));
    assert_eq!(facts.response_status_code, Some(500));
    let missing = PolicyInspectError::PolicyNotFound {
        policy_name: "p".to_owned(),
    }
    .facts();
    assert_eq!(missing.class_name, "HTTPException");
    assert_eq!(missing.message.as_deref(), Some("Policy 'p' not found"));
    let auth = PolicyInspectError::DefaultAuth(AuthError::NonStringApiKey).facts();
    assert_eq!(auth.class_name, "Exception");
    assert_eq!(auth.status_code, None);
}

#[test]
fn decode_validate_request_requires_the_policies_object() {
    let missing = decode_validate_request(b"{}").unwrap_err();
    assert_eq!(missing.to_string(), "Field required");
    let null = decode_validate_request(b"null").unwrap_err();
    assert_eq!(null.to_string(), "Field required");
    let request = decode_validate_request(br#"{"policies":{"healthcare":{}}}"#).unwrap();
    assert_eq!(request.policies.len(), 1);
}

#[test]
fn decode_validate_request_rejects_extra_and_malformed_bodies() {
    let extra = decode_validate_request(br#"{"policies":{},"extra":1}"#).unwrap_err();
    assert_eq!(extra.to_string(), "Extra inputs are not permitted");
    let malformed = decode_validate_request(b"{").unwrap_err();
    assert_eq!(malformed.to_string(), "JSON decode error");
    let trailing = decode_validate_request(br#"{"policies":{}} {}"#).unwrap_err();
    assert_eq!(trailing.to_string(), "JSON decode error");
}

#[test]
fn decode_resolve_request_ignores_unknown_fields_and_keeps_nulls() {
    let request =
        decode_resolve_request(br#"{"model":"gpt-4","extra":1,"team_alias":null}"#).unwrap();
    assert_eq!(request.model.as_deref(), Some("gpt-4"));
    assert_eq!(request.team_alias, None);
    let wrong = decode_resolve_request(br#"{"tags":[1]}"#).unwrap_err();
    assert_eq!(wrong.to_string(), "Input should be a valid string");
}

#[test]
fn decode_match_context_rejects_unknown_fields_and_wrong_types() {
    let unknown = decode_match_context(br#"{"extra":1}"#).unwrap_err();
    assert_eq!(unknown.to_string(), "Extra inputs are not permitted");
    let tags = decode_match_context(br#"{"tags":"healthcare"}"#).unwrap_err();
    assert_eq!(tags.to_string(), "Input should be a valid list");
    let context = decode_match_context(br#"{"team_alias":"team-a","tags":["a","b"]}"#).unwrap();
    assert_eq!(context.team_alias.as_deref(), Some("team-a"));
    assert_eq!(context.tags, Some(texts(&["a", "b"])));
}

#[rstest]
#[case::empty("", "Field required")]
#[case::null("null", "Field required")]
#[case::blank("  ", "JSON decode error")]
fn decode_decoders_map_empty_null_and_blank_bodies(#[case] text: &str, #[case] expected: &str) {
    let bytes = text.as_bytes();
    let validate_error = decode_validate_request(bytes).unwrap_err();
    assert_eq!(validate_error.to_string(), expected);
    let resolve_error = decode_resolve_request(bytes).unwrap_err();
    assert_eq!(resolve_error.to_string(), expected);
    let context_error = decode_match_context(bytes).unwrap_err();
    assert_eq!(context_error.to_string(), expected);
}
