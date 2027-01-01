#![cfg(test)]

mod a2a_agents;
mod acompletion_calls;
mod dispatch_list_cases;
mod interaction_calls;
mod selection;
mod tool_calls;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::messages_context_clear::error::ContextManagementError;
use betterlite_error::error::details::ApiDetails;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError, GenericFailure};
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericStream};
use betterlite_sdk::router_generic::RouterGeneric;
use bytes::Bytes;
use futures_util::StreamExt as _;
use futures_util::stream;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;

use super::failure::{class_failure, generic_failure, stream_failure};
use super::{calls_routing, routed, router_routing, stream_items, take_hidden_params};
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::google_sdk_call::executors::SourceStream;
use crate::app::inference::router_calls::router_calls;
use crate::messages_call::outcome::{MessagesOutcome, MessagesRouting};
use crate::messages_call::{CallFailure, MessagesCallError};
use crate::proxy_router::handle::RouterHandle;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::sse_data_generator::types::{FailureKind, FailureType};
use crate::state::ServerState;
use crate::stream_chunks::StreamItem;

const FALLBACK: &str = include_str!("fixtures/fallback.yaml");
const FACTS: &str = include_str!("fixtures/facts.yaml");
const WILDCARD: &str = include_str!("fixtures/wildcard.yaml");
const REGION: &str = include_str!("fixtures/region.yaml");
const GEMINI_ANSWER: &str = include_str!("../google_sdk_call/fixtures/gemini_answer.json");
// git refuses a blank line at a file's end, so the blank line that ends the last event is added here
const GEMINI_STREAM: &str = concat!(
    include_str!("../google_sdk_call/fixtures/gemini_stream.sse"),
    "\n"
);
const CHAT_ANSWER: &str = include_str!("../google_sdk_call/fixtures/chat_answer.json");
const CHAT: &str = include_str!("fixtures/chat.yaml");
const CHAT_GENERATED: &str = include_str!("fixtures/chat_generated.yaml");
const JSON_HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];
const SSE_HEADERS: [(&str, &str); 1] = [("content-type", "text/event-stream")];
const COOLDOWN_MESSAGE: &str = "No deployments available for selected model, Try again in 12.5 seconds. Passed model=primary. pre-call-checks=true, cooldown_list=[]";

fn configured(source: &str) -> Arc<ServerState> {
    let variables = BTreeMap::new();
    let config = ConfigLoader {
        lookup: variables.clone(),
    }
    .load(source)
    .unwrap();
    let executor = chat_executor(&config, &variables, StdRng::seed_from_u64(5)).unwrap();
    let memory = shared(
        Arc::clone(&executor.model_cost),
        executor.client.clone(),
        variables,
    )
    .unwrap();
    Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(memory),
    ))
}

fn installed(source: &str) -> Arc<ServerState> {
    let state = configured(source);
    assert!(
        state
            .shared
            .router
            .install_from_config(&state.config, false, RouterConstruction::default())
            .unwrap()
    );
    state
}

// the config loader keeps no team or blocked model_info keys, so the router rows get them here
fn facts() -> Arc<ServerState> {
    let state = configured(FACTS);
    let mut parts = RouterParts::from_config(&state.config, false, RouterConstruction::default());
    let team = &mut parts.entries[1].model_info;
    team.insert("team_id".to_owned(), Json::Text("team-a".to_owned()));
    team.insert(
        "team_public_model_name".to_owned(),
        Json::Text("team-gemini".to_owned()),
    );
    parts.entries[2]
        .model_info
        .insert("blocked".to_owned(), Json::Bool(true));
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
    state
}

fn generic(state: &Arc<ServerState>) -> Arc<RouterGeneric> {
    router_calls(state).unwrap().generic
}

fn routing_for(route_type: &'static str, state: &Arc<ServerState>) -> Arc<dyn MessagesRouting> {
    router_routing(route_type, Arc::clone(&state.shared.router), generic(state))
}

fn table_routing(route_type: &'static str, state: &Arc<ServerState>) -> Arc<dyn MessagesRouting> {
    let calls = router_calls(state).unwrap();
    calls_routing(route_type, Arc::clone(&state.shared.router), &calls)
}

fn upstream(status: &str, headers: &[(&str, &str)], body: &str) -> Serving {
    serve(reply(status, headers, body), Duration::ZERO).unwrap()
}

fn fallback_state(primary: SocketAddr, backup: SocketAddr) -> Arc<ServerState> {
    installed(
        &FALLBACK
            .replace("PRIMARY_HOST", &primary.to_string())
            .replace("BACKUP_HOST", &backup.to_string()),
    )
}

fn request(model: &str) -> JsonMap {
    serde_json::from_str(&format!(
        r#"{{"model":"{model}","contents":[{{"role":"user","parts":[{{"text":"hi"}}]}}]}}"#
    ))
    .unwrap()
}

fn model_id(outcome: &MessagesOutcome) -> Option<&str> {
    let (MessagesOutcome::Message { hidden, .. } | MessagesOutcome::Stream { hidden, .. }) =
        outcome;
    hidden.get("model_id").and_then(JsonValue::as_str)
}

fn call_failure(answer: Result<MessagesOutcome, MessagesCallError>) -> CallFailure {
    let Err(MessagesCallError::Call(failure)) = answer else {
        panic!("the routing did not answer a call failure");
    };
    *failure
}

fn api_class(status: u16, body_type: Option<&str>, message: &str) -> ErrorClass {
    ErrorClass::Api(Box::new(ApiDetails {
        context: ErrorContext {
            message: message.to_owned(),
            model: Some("primary".to_owned()),
            provider: Some(String::new()),
            max_retries: None,
            num_retries: None,
            body_type: body_type.map(str::to_owned),
            body_param: None,
            body_code: None,
        },
        status,
    }))
}

// selection_error's shape for a generic call: the router's text and type on a plain class
fn router_plain(body_type: Option<&str>) -> ErrorClass {
    let ErrorClass::Unclassified(mut context) = plain_error(COOLDOWN_MESSAGE) else {
        panic!("a plain error is no unclassified class");
    };
    context.body_type = body_type.map(str::to_owned);
    ErrorClass::Unclassified(context)
}

#[rstest]
#[case::generic(routing_for)]
#[case::table_fallback(table_routing)]
#[tokio::test]
async fn agenerate_content_reaches_the_upstream_through_the_router(
    #[case] routing_for_call: fn(&'static str, &Arc<ServerState>) -> Arc<dyn MessagesRouting>,
) {
    let primary = upstream("200 OK", &JSON_HEADERS, GEMINI_ANSWER);
    let backup = upstream("200 OK", &JSON_HEADERS, GEMINI_ANSWER);
    let state = fallback_state(primary.address, backup.address);
    let routing = routing_for_call("agenerate_content", &state);
    let outcome = routing
        .route_call(request("primary"), false, None)
        .await
        .unwrap();
    assert_eq!(model_id(&outcome), Some("primary-one"));
    let MessagesOutcome::Message { body, .. } = outcome else {
        panic!("the router answered no message");
    };
    assert!(body.contains_key("candidates"));
    assert!(!body.contains_key("_hidden_params"));
    let sent = primary.finish().unwrap();
    assert!(
        sent.line
            .contains("/models/gemini-2.0-flash:generateContent"),
        "{}",
        sent.line
    );
    assert!(matches!(backup.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn agenerate_content_falls_back_to_the_second_deployment_on_a_500() {
    let primary = upstream(
        "500 Internal Server Error",
        &JSON_HEADERS,
        r#"{"error":{"code":500,"message":"upstream broke"}}"#,
    );
    let backup = upstream("200 OK", &JSON_HEADERS, GEMINI_ANSWER);
    let state = fallback_state(primary.address, backup.address);
    let routing = routing_for("agenerate_content", &state);
    let outcome = routing
        .route_call(request("primary"), false, None)
        .await
        .unwrap();
    assert_eq!(model_id(&outcome), Some("backup-one"));
    assert!(primary.finish().unwrap().line.contains("gemini-2.0-flash"));
    assert!(backup.finish().unwrap().line.contains("gemini-1.5-flash"));
}

#[tokio::test]
async fn specific_deployment_routes_a_deployment_name() {
    let primary = upstream("200 OK", &JSON_HEADERS, GEMINI_ANSWER);
    let backup = upstream("200 OK", &JSON_HEADERS, GEMINI_ANSWER);
    let state = fallback_state(primary.address, backup.address);
    let routing = routing_for("agenerate_content", &state);
    let outcome = routing
        .route_call(request("gemini/gemini-1.5-flash"), true, None)
        .await
        .unwrap();
    assert_eq!(model_id(&outcome), Some("backup-one"));
    assert!(backup.finish().unwrap().line.contains("gemini-1.5-flash"));
}

#[tokio::test]
async fn agenerate_content_stream_answers_the_frames() {
    let primary = upstream("200 OK", &SSE_HEADERS, GEMINI_STREAM);
    let backup = upstream("200 OK", &JSON_HEADERS, GEMINI_ANSWER);
    let state = fallback_state(primary.address, backup.address);
    let routing = routing_for("agenerate_content_stream", &state);
    let outcome = routing
        .route_call(request("primary"), false, None)
        .await
        .unwrap();
    assert_eq!(model_id(&outcome), Some("primary-one"));
    let MessagesOutcome::Stream { source, .. } = outcome else {
        panic!("the router answered no stream");
    };
    let frames: Vec<Bytes> = source
        .items
        .map(|item| {
            let Ok(StreamItem::Bytes(frame)) = item else {
                panic!("a routed frame is not raw bytes");
            };
            frame
        })
        .collect()
        .await;
    assert_eq!(frames.concat(), GEMINI_STREAM.as_bytes());
    assert!(
        primary
            .finish()
            .unwrap()
            .line
            .contains("streamGenerateContent")
    );
}

// a clientside key makes the router stamp a request-scoped id, and the chat call still reaches the configured row with the caller's key
#[rstest]
#[case::configured_id(CHAT)]
#[case::generated_id(CHAT_GENERATED)]
#[tokio::test]
async fn a_caller_key_reaches_the_chat_deployment_the_router_copied(#[case] config: &str) {
    let openai = upstream("200 OK", &JSON_HEADERS, CHAT_ANSWER);
    let state = installed(&config.replace("OPENAI_HOST", &openai.address.to_string()));
    let routing = routing_for("agenerate_content", &state);
    let mut data = request("chat");
    data.insert("api_key".to_owned(), JsonValue::from("caller-key"));
    let outcome = routing.route_call(data, false, None).await.unwrap();
    let routed_id = model_id(&outcome).map(str::to_owned);
    assert!(routed_id.is_some_and(|id| id != "chat-one"));
    let sent = openai.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/chat/completions HTTP/1.1");
    let head = sent.head.to_ascii_lowercase();
    assert!(head.contains("authorization: bearer caller-key"), "{head}");
}

#[tokio::test]
async fn a_router_rate_limit_answers_a_call_failure_with_its_cooldown() {
    let state = installed(REGION);
    let routing = routing_for("agenerate_content", &state);
    let mut data = request("primary");
    data.insert("allowed_model_region".to_owned(), JsonValue::from("apac"));
    // the router runs its pre-call checks only when the call carries messages or input
    let messages = serde_json::from_str(r#"[{"role":"user","content":"hi"}]"#).unwrap();
    data.insert("messages".to_owned(), messages);
    let failure = call_failure(routing.route_call(data, false, None).await);
    // RouterRateLimitError carries no status_code, so the proxy answers it as a 500 with the router's type
    assert!(
        failure
            .message
            .starts_with("No deployments available for selected model, Try again in 5"),
        "{}",
        failure.message
    );
    assert_eq!(failure.status, Some(500));
    assert_eq!(failure.error_type.as_deref(), Some("rate_limit_error"));
    assert_eq!(failure.cooldown.map(f64::to_bits), Some(5.0_f64.to_bits()));
}

#[tokio::test]
async fn unknown_route_type_is_a_500_that_names_it() {
    let state = installed(FACTS);
    let routing = routing_for("amystery_call", &state);
    let failure = call_failure(routing.route_call(request("primary"), false, None).await);
    assert_eq!(failure.status, Some(500));
    assert!(
        failure.message.contains("amystery_call"),
        "{}",
        failure.message
    );
}

#[rstest]
#[case::agent("a2a/my-agent", true)]
#[case::model("primary", false)]
#[tokio::test]
async fn an_a2a_model_answers_not_built_without_an_upstream_request(
    #[case] model: &str,
    #[case] refused: bool,
) {
    let primary = upstream("200 OK", &JSON_HEADERS, GEMINI_ANSWER);
    let backup = upstream("200 OK", &JSON_HEADERS, GEMINI_ANSWER);
    let state = fallback_state(primary.address, backup.address);
    let routing = routing_for("agenerate_content", &state);
    let answer = routing.a2a_agent(request(model)).await;
    assert_eq!(answer.is_some(), refused);
    if let Some(result) = answer {
        let failure = call_failure(result);
        assert!(
            failure.message.contains("A2A agent routing"),
            "{}",
            failure.message
        );
    }
    assert!(matches!(primary.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn a2a_check_without_a_model_answers_none() {
    let state = installed(FACTS);
    let routing = routing_for("agenerate_content", &state);
    assert!(routing.a2a_agent(JsonMap::new()).await.is_none());
}

#[derive(Debug, Clone, Copy)]
enum Fact {
    ModelNames,
    Recognized,
    DeploymentName,
    TeamPublic,
    Blocked,
    Lookup,
}

fn ask(routing: &dyn MessagesRouting, fact: Fact, model: &str) -> bool {
    match fact {
        Fact::ModelNames => routing.model_names_has(model),
        Fact::Recognized => routing.is_recognized_model(model),
        Fact::DeploymentName => routing.is_deployment_name(model),
        Fact::TeamPublic => routing.team_public_model_names_has(model),
        Fact::Blocked => routing.all_blocked(model, None),
        Fact::Lookup => !routing.deployments_for(model).is_empty(),
    }
}

#[rstest]
#[case::name(Fact::ModelNames, "primary", true)]
#[case::unknown_name(Fact::ModelNames, "mystery", false)]
#[case::recognized_id(Fact::Recognized, "primary-one", true)]
#[case::unrecognized(Fact::Recognized, "mystery", false)]
#[case::deployment_name(Fact::DeploymentName, "gemini/gemini-2.0-flash", true)]
#[case::group_is_no_deployment_name(Fact::DeploymentName, "primary", false)]
#[case::team_public(Fact::TeamPublic, "team-gemini", true)]
#[case::not_team_public(Fact::TeamPublic, "primary", false)]
#[case::paused(Fact::Blocked, "paused", true)]
#[case::serving(Fact::Blocked, "primary", false)]
#[case::group_rows(Fact::Lookup, "primary", true)]
#[case::no_rows(Fact::Lookup, "mystery", false)]
#[tokio::test]
async fn router_facts_answer_from_the_installed_router(
    #[case] fact: Fact,
    #[case] model: &str,
    #[case] expected: bool,
) {
    let state = facts();
    let routing = routing_for("agenerate_content", &state);
    assert_eq!(ask(routing.as_ref(), fact, model), expected);
}

#[rstest]
#[case::names(Fact::ModelNames, "primary")]
#[case::recognized(Fact::Recognized, "primary")]
#[case::deployment_name(Fact::DeploymentName, "gemini/gemini-2.0-flash")]
#[case::team_public(Fact::TeamPublic, "team-gemini")]
#[case::blocked(Fact::Blocked, "paused")]
#[case::lookup(Fact::Lookup, "primary")]
#[tokio::test]
async fn router_facts_answer_no_while_the_handle_is_empty(#[case] fact: Fact, #[case] model: &str) {
    let state = facts();
    let routing = router_routing(
        "agenerate_content",
        Arc::new(RouterHandle::default()),
        generic(&state),
    );
    assert!(!ask(routing.as_ref(), fact, model));
    assert!(
        routing
            .map_team_model(Some("team-gemini"), "team-a")
            .is_none()
    );
    assert!(!routing.has_default_or_pattern());
}

#[rstest]
#[case::own_team("team-a", Some("team-gemini"))]
#[case::other_team("team-b", None)]
#[tokio::test]
async fn map_team_model_names_the_team_model(
    #[case] team_id: &str,
    #[case] expected: Option<&str>,
) {
    let state = facts();
    let routing = routing_for("agenerate_content", &state);
    assert_eq!(
        routing
            .map_team_model(Some("team-gemini"), team_id)
            .as_deref(),
        expected
    );
}

#[rstest]
#[case::named_groups(FACTS, false)]
#[case::wildcard(WILDCARD, true)]
#[tokio::test]
async fn has_default_or_pattern_follows_the_starred_names(
    #[case] source: &str,
    #[case] expected: bool,
) {
    let state = installed(source);
    let routing = routing_for("agenerate_content", &state);
    assert_eq!(routing.has_default_or_pattern(), expected);
    assert!(!routing.pass_through_all_models());
}

#[rstest]
#[case::router_rate_limit(
    api_class(429, Some("rate_limit_error"), COOLDOWN_MESSAGE),
    Some(12.5_f64)
)]
#[case::all_in_cooldown(
    api_class(429, Some("all_deployments_in_cooldown"), COOLDOWN_MESSAGE),
    Some(12.5_f64)
)]
#[case::untyped_429(api_class(429, None, COOLDOWN_MESSAGE), None)]
#[case::other_type(api_class(429, Some("invalid_request_error"), COOLDOWN_MESSAGE), None)]
#[case::other_status(api_class(503, Some("rate_limit_error"), COOLDOWN_MESSAGE), None)]
#[case::no_seconds(
    api_class(429, Some("rate_limit_error"), "No deployments available"),
    None
)]
#[case::no_suffix(api_class(429, Some("rate_limit_error"), "Try again in 12.5"), None)]
#[case::not_a_number(
    api_class(429, Some("rate_limit_error"), "Try again in soon seconds."),
    None
)]
#[case::plain(plain_error("Try again in 3.0 seconds."), None)]
#[case::generic_selection(router_plain(Some("rate_limit_error")), Some(12.5_f64))]
#[case::generic_cooldown(router_plain(Some("all_deployments_in_cooldown")), Some(12.5_f64))]
#[case::plain_other_type(router_plain(Some("invalid_request_error")), None)]
#[case::plain_untyped(router_plain(None), None)]
fn class_failure_reads_the_router_cooldown(
    #[case] class: ErrorClass,
    #[case] cooldown: Option<f64>,
) {
    let failure = call_failure(Err(class_failure(&class)));
    assert_eq!(
        failure.cooldown.map(f64::to_bits),
        cooldown.map(f64::to_bits)
    );
}

#[test]
fn class_failure_keeps_the_status_text_and_type() {
    let failure = call_failure(Err(class_failure(&api_class(
        429,
        Some("rate_limit_error"),
        COOLDOWN_MESSAGE,
    ))));
    assert_eq!(failure.status, Some(429));
    assert_eq!(failure.message, COOLDOWN_MESSAGE);
    assert_eq!(failure.error_type.as_deref(), Some("rate_limit_error"));
    let plain = call_failure(Err(class_failure(&plain_error("broke"))));
    assert_eq!(plain.status, Some(500));
    assert_eq!(plain.message, "broke");
    assert_eq!(plain.error_type, None);
    assert_eq!(plain.param, None);
    assert!(plain.headers.is_empty());
    assert!(plain.cooldown.is_none());
}

#[rstest]
#[case::class(
    GenericError::from(api_class(429, Some("rate_limit_error"), COOLDOWN_MESSAGE)),
    429
)]
#[case::argument(GenericError::from(FailureCause::Argument { key: "model".to_owned(), expected: "a string" }), 500)]
#[case::unknown(GenericError::UnknownCallType("amystery_call".to_owned()), 500)]
fn generic_failure_keeps_a_class_status(#[case] error: GenericError, #[case] status: u16) {
    let message = error.to_string();
    let MessagesCallError::Call(failure) = generic_failure(error) else {
        panic!("the router error is no call failure");
    };
    assert_eq!(failure.status, Some(status));
    assert_eq!(failure.message, message);
}

// the router hands the polyfill error back as it was raised, so the route answers it on its context branch
#[test]
fn generic_failure_keeps_a_context_error() {
    let cause = FailureCause::Context {
        class: api_class(400, None, "bad edit"),
        error: ContextManagementError {
            status_code: 400,
            message: "the edit is refused".to_owned(),
        },
    };
    let MessagesCallError::Context(context) = generic_failure(GenericError::from(cause)) else {
        panic!("the context error became a call failure");
    };
    assert_eq!(context.status, 400);
    assert_eq!(context.message, "the edit is refused");
}

fn headed_failure(cause: FailureCause, headers: &ResponseHeaders) -> GenericError {
    GenericError::Failed(Box::new(GenericFailure {
        cause,
        failed_deployment_id: None,
        retry_skip_deployment_id: None,
        response_headers: Some(Box::new(headers.clone())),
    }))
}

#[rstest]
#[case::class(FailureCause::Class(api_class(500, None, "the upstream broke")), 500)]
#[case::argument(FailureCause::Argument { key: "model".to_owned(), expected: "a string" }, 500)]
#[case::rate_limit(
    FailureCause::Class(api_class(429, Some("rate_limit_error"), COOLDOWN_MESSAGE)),
    429
)]
fn provider_headers_reach_the_call_failure(#[case] cause: FailureCause, #[case] status: u16) {
    let headers: ResponseHeaders = [
        (String::from("x-request-id"), String::from("req-7")),
        (
            String::from("x-ratelimit-remaining-requests"),
            String::from("9"),
        ),
    ]
    .into_iter()
    .collect();
    let failure = call_failure(Err(generic_failure(headed_failure(cause, &headers))));
    assert_eq!(failure.status, Some(status));
    assert_eq!(failure.provider_headers, Some(Box::new(headers)));
}

#[test]
fn provider_headers_are_absent_on_a_class_failure() {
    let failure = call_failure(Err(class_failure(&plain_error("broke"))));
    assert_eq!(failure.provider_headers, None);
    let unknown = generic_failure(GenericError::UnknownCallType("amystery_call".to_owned()));
    assert_eq!(call_failure(Err(unknown)).provider_headers, None);
}

#[test]
fn routed_json_moves_the_hidden_params_out_of_the_body() {
    let answer: Json =
        serde_json::from_str(r#"{"id":"one","_hidden_params":"not an object"}"#).unwrap();
    let Ok(MessagesOutcome::Message { body, hidden }) = routed(GenericOutcome::Json(answer)) else {
        panic!("the JSON body was not a message");
    };
    assert!(hidden.is_empty());
    assert!(!body.contains_key("_hidden_params"));
    assert_eq!(body.get("id").and_then(JsonValue::as_str), Some("one"));
}

#[rstest]
#[case::text(GenericOutcome::Json(Json::Text("plain".to_owned())))]
#[case::bytes(GenericOutcome::Bytes(b"raw".to_vec()))]
fn routed_answer_that_is_no_object_or_stream_fails(#[case] outcome: GenericOutcome) {
    let failure = call_failure(routed(outcome));
    assert_eq!(failure.status, Some(500));
}

#[tokio::test]
async fn routed_stream_ends_after_a_failed_read() {
    let items = vec![
        Ok(StreamItem::Bytes(Bytes::from_static(b"data: one\n\n"))),
        Err(stream_failure("the provider broke".to_owned())),
        Ok(StreamItem::Bytes(Bytes::from_static(b"data: two\n\n"))),
    ];
    let reader = SourceStream {
        items: stream::iter(items).boxed(),
        hidden: HiddenParams::new(),
    };
    let read: Vec<_> = stream_items(Box::new(reader)).collect().await;
    assert_eq!(read.len(), 2);
    let Ok(StreamItem::Bytes(first)) = &read[0] else {
        panic!("the first frame was lost");
    };
    assert_eq!(first.as_ref(), b"data: one\n\n");
    let Err(failure) = &read[1] else {
        panic!("the failed read was not reported");
    };
    assert!(failure.message.contains("the provider broke"));
    assert_eq!(failure.kind, FailureKind::Other);
}

// a read that fails with a class of its own, as a bridged stream's error event does after data
struct ClassedFailure(Option<GenericError>);

#[async_trait]
impl GenericStream for ClassedFailure {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, GenericError> {
        self.0.take().map_or(Ok(None), Err)
    }

    async fn close(&mut self) {}

    fn hidden_params(&self) -> HiddenParams {
        HiddenParams::new()
    }

    fn has_buffered_provider_output(&self) -> bool {
        false
    }

    fn chunks(&self) -> Option<Vec<Json>> {
        None
    }

    fn messages(&self) -> Option<Vec<Json>> {
        None
    }

    fn model(&self) -> Option<String> {
        None
    }
}

#[tokio::test]
async fn routed_stream_failure_keeps_the_status_type_and_message_of_its_class() {
    let class = api_class(429, Some("rate_limit_error"), "slow down");
    let reader = ClassedFailure(Some(GenericError::from(class)));
    let read: Vec<_> = stream_items(Box::new(reader)).collect().await;
    assert_eq!(read.len(), 1);
    let Err(failure) = &read[0] else {
        panic!("the failed read was not reported");
    };
    assert_eq!(failure.status_code, Some(429));
    assert_eq!(
        failure.error_type,
        FailureType::Text("rate_limit_error".to_owned())
    );
    assert!(failure.message.contains("slow down"), "{}", failure.message);
}

// get_hidden_params_dict: an object under _hidden_params is the hidden params and leaves the body; any other value leaves it too and counts as none
#[rstest]
#[case::object(r#"{"id":"one","_hidden_params":{"model_id":"m-1"}}"#, Some("m-1"))]
#[case::text(r#"{"id":"one","_hidden_params":"not an object"}"#, None)]
#[case::absent(r#"{"id":"one"}"#, None)]
fn take_hidden_params_takes_only_an_object(#[case] text: &str, #[case] model_id: Option<&str>) {
    let mut fields: HiddenParams = serde_json::from_str(text).unwrap();
    let hidden = take_hidden_params(&mut fields);
    let taken = hidden.get("model_id").and_then(|value| match value {
        Json::Text(id) => Some(id.as_str()),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
    });
    assert_eq!(taken, model_id);
    assert_eq!(hidden.is_empty(), model_id.is_none());
    assert!(!fields.contains_key("_hidden_params"));
    assert!(fields.contains_key("id"));
}

#[rstest]
#[case::create("avector_store_file_create", "POST /vector_stores/vs_a/files")]
#[case::list("avector_store_file_list", "GET /vector_stores/vs_a/files")]
#[case::retrieve("avector_store_file_retrieve", "GET /vector_stores/vs_a/files/f")]
#[case::content(
    "avector_store_file_content",
    "GET /vector_stores/vs_a/files/f/content"
)]
#[case::update("avector_store_file_update", "POST /vector_stores/vs_a/files/f")]
#[case::delete("avector_store_file_delete", "DELETE /vector_stores/vs_a/files/f")]
#[tokio::test]
async fn vector_file_route_uses_its_call_type(#[case] route: &'static str, #[case] target: &str) {
    let mock = upstream("200 OK", &JSON_HEADERS, r#"{"id":"f"}"#);
    let source = format!(
        "{FACTS}\nlitellm_settings:\n  api_base: http://{}\n  api_key: sk-global\n",
        mock.address
    );
    let state = installed(&source);
    let routing = table_routing(route, &state);
    let data = serde_json::from_str(
        r#"{"model":null,"vector_store_id":"vs_a","file_id":"f","attributes":{}}"#,
    )
    .unwrap();
    let handle = logging(3.0_f64);
    let outcome = routing
        .route_call(data, false, Some(Arc::clone(&handle.state)))
        .await
        .unwrap();
    let MessagesOutcome::Message { body, hidden } = outcome else {
        panic!("file calls do not stream");
    };
    assert_eq!(body.get("id").and_then(JsonValue::as_str), Some("f"));
    assert!(!body.contains_key("_hidden_params"));
    assert_eq!(
        hidden.get("litellm_call_id").and_then(JsonValue::as_str),
        Some("state-call")
    );
    assert!(
        handle
            .state
            .lock()
            .unwrap()
            .optional_params
            .contains_key("vector_store_id")
    );
    assert_eq!(mock.finish().unwrap().line, format!("{target} HTTP/1.1"));
}

#[tokio::test]
async fn vector_file_fallback_keeps_the_request_log() {
    let primary = upstream(
        "500 Internal Server Error",
        &JSON_HEADERS,
        "try another deployment",
    );
    let backup = upstream("200 OK", &JSON_HEADERS, r#"{"id":"f"}"#);
    let source = FALLBACK
        .replace("PRIMARY_HOST", &primary.address.to_string())
        .replace("BACKUP_HOST", &backup.address.to_string())
        .replace("gemini/gemini-2.0-flash", "openai/text-embedding-3-small")
        .replace("gemini/gemini-1.5-flash", "openai/text-embedding-3-large");
    let state = installed(&source);
    let routing = table_routing("avector_store_file_create", &state);
    let data =
        serde_json::from_str(r#"{"model":"primary","vector_store_id":"vs_a","file_id":"f"}"#)
            .unwrap();
    let handle = logging(0.0_f64);
    let outcome = routing
        .route_call(data, false, Some(handle.state))
        .await
        .unwrap();
    let MessagesOutcome::Message { body, hidden } = outcome else {
        panic!("file calls do not stream");
    };
    assert_eq!(body.get("id").and_then(JsonValue::as_str), Some("f"));
    assert_eq!(
        hidden.get("litellm_call_id").and_then(JsonValue::as_str),
        Some("state-call")
    );
    let target = "POST /vector_stores/vs_a/files HTTP/1.1";
    assert_eq!(primary.finish().unwrap().line, target);
    assert_eq!(backup.finish().unwrap().line, target);
}
