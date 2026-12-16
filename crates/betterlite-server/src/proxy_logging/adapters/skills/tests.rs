#![cfg(test)]

mod advisor;
mod continuation;
mod database;
mod sandbox;
mod support;

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::ProxyTrust;
use betterlite_core::api::messages_advisor::sub_call::AdvisorSubCalls as _;
use betterlite_core::api::messages_dispatch::records::MessagesDispatchInput;
use betterlite_core::api::messages_native_call::records::{CallSettings, MessagesNativeCallResult};
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::api::skills::wiring::lookup::{SkillLookup, SkillRow};
use betterlite_core::api::skills::wiring::messages::MessagesDispatchService as _;
use betterlite_core::routes::CallType;
use betterlite_core::skills::store::SkillPage;
use betterlite_core::skills::store::repository::{SkillRepository as _, SkillWrite};
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use indexmap::IndexMap;
use pyo3::Python;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Number;

use crate::app::spend::cli_writer_store;
use crate::guardrails::callback_caps::traits::{PreCallReturn, ProxyCallback as _};
use crate::routes::tests::state_for;

use self::support::{
    MESSAGE, STREAM, anthropic_config, caller, capture, dispatch_input, no_database_config, object,
    principal,
};
use super::advisor::{AdvisorPorts, AdvisorTransport, build_ports};
use super::lookup::SkillsLookup;
use super::messages::{MessagesDispatchAdapter, MessagesDispatchAdapterError, request_map};
use super::repository::{OwnedSkillRepository, SKILL_LOOKUP_TIMEOUT, statement_timeout_setting};
use super::skills_hook;

struct CountingLookup {
    inner: SkillsLookup,
    calls: Arc<AtomicUsize>,
}

impl SkillLookup for CountingLookup {
    type Error = Infallible;

    fn fetch_skill(
        &self,
        skill_id: &str,
        principal: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Option<SkillRow>, Infallible>> + Send {
        let _previous = self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.fetch_skill(skill_id, principal)
    }
}

#[test]
fn skills_building_the_hook_starts_no_python() {
    let state = state_for(&no_database_config());
    assert!(Python::try_attach(|_| ()).is_none());
    let hook = skills_hook(&state);
    assert_eq!(hook.class_name(), "SkillsInjectionHook");
    assert!(Python::try_attach(|_| ()).is_none());
}

#[test]
fn skills_advisor_transport_serves_router_models_only() {
    let state = state_for(&anthropic_config("http://127.0.0.1:1"));
    let ports = build_ports(&state);
    let transport = AdvisorTransport {
        ports: Arc::downgrade(&ports),
    };
    assert!(transport.serves("messages-test"));
    assert!(!transport.serves("unlisted-model"));
}

#[tokio::test]
async fn skills_owned_repository_without_database_answers_no_db_connected() {
    let repository = OwnedSkillRepository {
        database: None,
        replica_availability: Availability::default(),
        lookup_timeout: SKILL_LOOKUP_TIMEOUT,
    };
    assert!(matches!(
        repository.availability().unwrap_err(),
        TableError::Database(DbError::NoDbConnected)
    ));
    assert!(matches!(
        repository
            .find_unique("litellm_skill_missing")
            .await
            .unwrap_err(),
        TableError::Database(DbError::NoDbConnected)
    ));
    assert!(matches!(
        repository
            .find_many(SkillPage::default(), None)
            .await
            .unwrap_err(),
        TableError::Database(DbError::NoDbConnected)
    ));
}

#[tokio::test]
async fn skills_owned_repository_without_database_refuses_writes() {
    let repository = OwnedSkillRepository {
        database: None,
        replica_availability: Availability::default(),
        lookup_timeout: SKILL_LOOKUP_TIMEOUT,
    };
    let write = SkillWrite {
        skill_id: String::from("litellm_skill_missing"),
        display_title: None,
        description: None,
        instructions: None,
        source: String::from("test"),
        metadata: None,
        file_content: None,
        file_name: None,
        file_type: None,
        created_by: String::from("user"),
        updated_by: String::from("user"),
    };
    assert!(matches!(
        repository.create(write).await.unwrap_err(),
        TableError::Database(DbError::NoDbConnected)
    ));
    assert!(matches!(
        repository
            .delete("litellm_skill_missing")
            .await
            .unwrap_err(),
        TableError::Database(DbError::NoDbConnected)
    ));
}

#[tokio::test]
async fn skills_lookup_without_database_finds_no_skill() {
    let lookup = SkillsLookup::new(None);
    let found = lookup
        .fetch_skill("litellm_skill_missing", &principal())
        .await
        .unwrap();
    assert_eq!(found, None);
}

#[tokio::test]
async fn skills_chat_request_without_database_answers_missing_store() {
    let state = state_for(&no_database_config());
    assert!(cli_writer_store(&state).is_none());
    let hook = skills_hook(&state);
    let (logs, _guard) = capture();
    let mut data = object(
        r#"{"model":"gpt-4o-mini","messages":[{"role":"user","content":"hi"}],"container":{"skills":[{"skill_id":"litellm_skill_missing"}]}}"#,
    );
    let before = data.clone();
    let outcome = hook
        .pre_call(&principal(), &mut data, CallType::Completion)
        .await
        .unwrap();
    assert_eq!(outcome, PreCallReturn::Unchanged);
    assert_eq!(data, before);
    let warnings = logs.warnings();
    assert!(warnings.iter().any(|warning| warning
        == "SkillsInjectionHook: Skill 'litellm_skill_missing' not found in LiteLLM DB"));
    assert!(
        !warnings
            .iter()
            .any(|warning| warning.contains("Error fetching skill"))
    );
}

#[tokio::test]
async fn skills_chat_request_without_skills_passes_unchanged() {
    let state = state_for(&no_database_config());
    let hook = skills_hook(&state);
    let (logs, _guard) = capture();
    let mut data = object(r#"{"model":"gpt-4o-mini","messages":[{"role":"user","content":"hi"}]}"#);
    let before = data.clone();
    let outcome = hook
        .pre_call(&principal(), &mut data, CallType::Completion)
        .await
        .unwrap();
    assert_eq!(outcome, PreCallReturn::Unchanged);
    assert_eq!(data, before);
    assert!(logs.warnings().is_empty());
}

#[tokio::test]
async fn skills_lookup_runs_only_for_skill_entries() {
    let state = state_for(&no_database_config());
    let calls = Arc::new(AtomicUsize::new(0));
    let lookup = CountingLookup {
        inner: SkillsLookup::new(None),
        calls: Arc::clone(&calls),
    };
    let hook = support::manual_hook(&state, lookup);
    let (logs, _guard) = capture();
    let mut with_skill = object(
        r#"{"model":"gpt-4o-mini","messages":[{"role":"user","content":"hi"}],"container":{"skills":[{"skill_id":"litellm_skill_missing"}]}}"#,
    );
    let before = with_skill.clone();
    hook.pre_call(&caller("alice"), &mut with_skill, CallType::Completion)
        .await
        .unwrap();
    assert_eq!(with_skill, before);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let warnings = logs.warnings();
    assert!(warnings.iter().any(|warning| warning
        == "SkillsInjectionHook: Skill 'litellm_skill_missing' not found in LiteLLM DB"));
    let mut without_skill =
        object(r#"{"model":"gpt-4o-mini","messages":[{"role":"user","content":"hi"}]}"#);
    let before_without = without_skill.clone();
    hook.pre_call(&caller("alice"), &mut without_skill, CallType::Completion)
        .await
        .unwrap();
    assert_eq!(without_skill, before_without);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(logs.warnings().len(), warnings.len());
}

#[tokio::test]
async fn skills_dispatch_turns_non_streaming_reply_into_response() {
    let upstream = serve(
        reply("200 OK", &[("content-type", "application/json")], MESSAGE),
        Duration::ZERO,
    )
    .unwrap();
    let api_base = format!("http://{}", upstream.address);
    let state = state_for(&anthropic_config(&api_base));
    let adapter = MessagesDispatchAdapter {
        ports: build_ports(&state),
    };
    let result = adapter
        .dispatch(dispatch_input(&api_base, false))
        .await
        .unwrap();
    let MessagesNativeCallResult::Native(entry) = result else {
        panic!("the dispatch adapter did not answer a native result");
    };
    let MessagesEntryResult::Response(answer) = *entry else {
        panic!("the dispatch adapter did not answer a response");
    };
    let rendered = serde_json::to_value(answer).unwrap();
    assert_eq!(
        rendered.get("id").and_then(|value| value.as_str()),
        Some("msg_1")
    );
    assert_eq!(
        rendered.get("type").and_then(|value| value.as_str()),
        Some("message")
    );
    assert_eq!(
        rendered
            .pointer("/content/0/text")
            .and_then(|value| value.as_str()),
        Some("hello")
    );
    let request = upstream.finish().unwrap();
    assert!(request.line.starts_with("POST /v1/messages "));
    assert!(request.body.contains("\"max_tokens\":16"));
}

#[tokio::test]
async fn skills_dispatch_refuses_streaming_reply() {
    let upstream = serve(
        reply("200 OK", &[("content-type", "text/event-stream")], STREAM),
        Duration::ZERO,
    )
    .unwrap();
    let api_base = format!("http://{}", upstream.address);
    let state = state_for(&anthropic_config(&api_base));
    let adapter = MessagesDispatchAdapter {
        ports: build_ports(&state),
    };
    let result = adapter.dispatch(dispatch_input(&api_base, true)).await;
    let Err(error) = result else {
        panic!("the dispatch adapter accepted a streaming reply");
    };
    assert_eq!(error.to_string(), "the messages continuation cannot stream");
    assert!(matches!(error, MessagesDispatchAdapterError::Stream));
    let request = upstream.finish().unwrap();
    assert!(request.line.starts_with("POST /v1/messages "));
}

#[test]
fn skills_request_map_carries_typed_request_fields() {
    let input: MessagesDispatchInput = serde_json::from_str(
        r#"{"request":{"model":"m","messages":[{"role":"user","content":"hello"}],"max_tokens":16,"metadata":{"user_id":"u1"},"stop_sequences":["stop"],"stream":true,"system":"sys","temperature":0.25,"thinking":{"type":"enabled"},"tool_choice":"auto","tools":[{"name":"tool"}],"top_k":7,"top_p":0.8,"container":{"skills":[]},"api_base":"http://127.0.0.1:1","custom_llm_provider":"anthropic","presanitized":true},"forwarded":{}}"#,
    )
    .unwrap();
    let mapped = request_map(&input).unwrap();
    let expected: JsonValue = serde_json::from_str(
        r#"{"model":"m","messages":[{"role":"user","content":"hello"}],"max_tokens":16,"metadata":{"user_id":"u1"},"stop_sequences":["stop"],"stream":true,"system":"sys","temperature":0.25,"thinking":{"type":"enabled"},"tool_choice":"auto","tools":[{"name":"tool"}],"top_k":7,"top_p":0.8,"container":{"skills":[]},"api_base":"http://127.0.0.1:1","custom_llm_provider":"anthropic"}"#,
    )
    .unwrap();
    assert_eq!(JsonValue::Object(mapped), expected);
}

#[test]
fn skills_request_map_refuses_forwarded_typed_field_collision() {
    let mut input = dispatch_input("http://127.0.0.1:1", false);
    input
        .forwarded
        .insert(String::from("model"), Json::Text(String::from("wrong")));
    let Err(error) = request_map(&input) else {
        panic!("the request map accepted a duplicate field");
    };
    assert_eq!(
        error.to_string(),
        "the messages request field model conflicts with the forwarded request map"
    );
    let MessagesDispatchAdapterError::DuplicateField { field } = error else {
        panic!("the request map did not name the duplicate field");
    };
    assert_eq!(field, "model");
}

#[test]
fn skills_request_map_preserves_forwarded_extras_and_sets_api_key() {
    let mut input = dispatch_input("http://127.0.0.1:1", false);
    input
        .forwarded
        .insert(String::from("extra"), Json::Bool(true));
    let mapped = request_map(&input).unwrap();
    assert_eq!(
        mapped.get("model"),
        Some(&JsonValue::String(String::from(
            "anthropic/claude-3-haiku-20240307"
        )))
    );
    assert_eq!(
        mapped.get("api_key"),
        Some(&JsonValue::String(String::from("sk-upstream")))
    );
    assert_eq!(mapped.get("extra"), Some(&JsonValue::Bool(true)));
}

#[test]
fn skills_request_map_refuses_client_handle() {
    let policy = Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap());
    let client = ProxiedClient::outbound(&policy).unwrap();
    let mut input = dispatch_input("http://127.0.0.1:1", false);
    input.request.as_mut().unwrap().client = Some(client);
    let Err(error) = request_map(&input) else {
        panic!("the request map accepted a client handle");
    };
    assert_eq!(
        error.to_string(),
        "the messages request field client cannot be sent through the gateway request map"
    );
    assert!(matches!(
        error,
        MessagesDispatchAdapterError::UnsupportedClient
    ));
}

#[test]
fn skills_statement_timeout_setting_clamps_lookup_deadline() {
    assert_eq!(statement_timeout_setting(Duration::from_millis(50)), "50ms");
    assert_eq!(statement_timeout_setting(Duration::ZERO), "1ms");
    let huge = Duration::from_millis(u64::MAX);
    assert_eq!(statement_timeout_setting(huge), "2147483647ms");
}

fn assert_transport_conflicts(
    ports: &AdvisorPorts,
    data: &JsonMap,
    model: &str,
    specific_deployment: bool,
    expected: &[&str],
) {
    let conflicts = ports.transport_conflicts(data, model, specific_deployment);
    assert_eq!(conflicts.as_slice(), expected);
}

#[test]
fn skills_transport_conflicts_accept_matching_and_absent_fields() {
    let state = state_for(&anthropic_config("http://127.0.0.1:1"));
    let ports = build_ports(&state);
    let deployment = &state.executor.deployments[0];
    let api_key = deployment
        .api_key
        .as_ref()
        .unwrap()
        .expose_secret()
        .to_owned();
    let mut matching = JsonMap::new();
    matching.insert(
        String::from("api_base"),
        JsonValue::String(deployment.api_base.clone()),
    );
    matching.insert(String::from("api_key"), JsonValue::String(api_key));
    matching.insert(
        String::from("timeout"),
        JsonValue::from(deployment.timeout_seconds),
    );
    assert_transport_conflicts(&ports, &matching, "messages-test", false, &[]);
    assert_transport_conflicts(&ports, &matching, &deployment.litellm_model, true, &[]);
    let conflicting =
        object(r#"{"api_base":"http://127.0.0.1:9","api_key":"sk-other","timeout":1}"#);
    let all = ["api_base", "api_key", "timeout"];
    assert_transport_conflicts(&ports, &conflicting, "messages-test", false, &all);
    assert_transport_conflicts(&ports, &conflicting, &deployment.litellm_model, true, &all);
    let nulls = object(r#"{"api_base":null,"api_key":null,"timeout":null}"#);
    assert_transport_conflicts(&ports, &nulls, "messages-test", false, &[]);
    let without_transport = object(r#"{"model":"messages-test"}"#);
    assert_transport_conflicts(&ports, &without_transport, "messages-test", false, &[]);
    assert_transport_conflicts(&ports, &conflicting, "unlisted", false, &[]);
}

#[test]
fn skills_transport_conflicts_ignore_deployments_without_api_key() {
    let state = state_for(&support::load(
        "model_list:\n  - model_name: messages-test\n    litellm_params:\n      model: anthropic/claude-3-haiku-20240307\n",
    ));
    let ports = build_ports(&state);
    let data = object(r#"{"api_key":"sk-explicit"}"#);
    assert_transport_conflicts(&ports, &data, "messages-test", false, &[]);
}

#[test]
fn skills_transport_conflicts_reject_empty_and_non_string_api_key() {
    let state = state_for(&anthropic_config("http://127.0.0.1:1"));
    let ports = build_ports(&state);
    let non_string = object(r#"{"api_key":7}"#);
    assert_transport_conflicts(&ports, &non_string, "messages-test", false, &["api_key"]);
    let empty = object(r#"{"api_key":""}"#);
    assert_transport_conflicts(&ports, &empty, "messages-test", false, &["api_key"]);
}

#[tokio::test]
async fn skills_dispatch_rejects_transport_conflicts_with_the_routed_deployment() {
    let state = state_for(&anthropic_config("http://127.0.0.1:1"));
    let adapter = MessagesDispatchAdapter {
        ports: build_ports(&state),
    };
    let mut input = dispatch_input("http://127.0.0.1:2", false);
    let request = input.request.as_mut().unwrap();
    request.model = String::from("messages-test");
    request.api_key = Some(SecretString::from("sk-explicit"));
    input
        .forwarded
        .insert(String::from("timeout"), Json::Number(Number::from(5_u64)));
    let Err(error) = adapter.dispatch(input).await else {
        panic!("the dispatch adapter accepted conflicting transport fields");
    };
    assert_eq!(
        error.to_string(),
        "the messages request transport fields api_base, api_key, timeout conflict with the routed deployment"
    );
    let MessagesDispatchAdapterError::TransportConflict { fields } = error else {
        panic!("the dispatch adapter did not report a transport conflict");
    };
    let expected: Vec<&'static str> = vec!["api_base", "api_key", "timeout"];
    assert_eq!(fields, expected);
}

#[tokio::test]
async fn skills_dispatch_refuses_input_without_request() {
    let state = state_for(&no_database_config());
    let adapter = MessagesDispatchAdapter {
        ports: build_ports(&state),
    };
    let input = MessagesDispatchInput {
        request: None,
        settings: CallSettings::default(),
        forwarded: IndexMap::new(),
    };
    let result = adapter.dispatch(input).await;
    let Err(error) = result else {
        panic!("the dispatch adapter accepted an input without a request");
    };
    assert_eq!(error.to_string(), "the messages input carries no request");
    assert!(matches!(
        error,
        MessagesDispatchAdapterError::MissingRequest
    ));
}

#[tokio::test]
async fn skills_dispatch_propagates_gateway_failure() {
    let body = r#"{"type":"error","error":{"type":"api_error","message":"upstream exploded"}}"#;
    let upstream = serve(
        reply(
            "500 Internal Server Error",
            &[("content-type", "application/json")],
            body,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let api_base = format!("http://{}", upstream.address);
    let state = state_for(&anthropic_config(&api_base));
    let adapter = MessagesDispatchAdapter {
        ports: build_ports(&state),
    };
    let result = adapter.dispatch(dispatch_input(&api_base, false)).await;
    let Err(error) = result else {
        panic!("the dispatch adapter accepted a failed reply");
    };
    assert!(matches!(error, MessagesDispatchAdapterError::Gateway(_)));
    let request = upstream.finish().unwrap();
    assert!(request.line.starts_with("POST /v1/messages "));
}
