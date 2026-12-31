#![cfg(test)]

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{serve, serve_each};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError, GenericFailure};
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, NoDeploymentFacts, RouterError, RouterStream,
};
use futures_util::StreamExt as _;
use indexmap::IndexMap;
use rstest::rstest;

use super::super::completion::router_answer;
use super::super::failure::router_failure;
use super::{RouterBatch, failed_item, stamp_group};
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::router_calls::router_calls;
use crate::messages_call::batch::{BatchAnswer, BatchAnswers, BatchRouting as _};
use crate::messages_call::outcome::MessagesOutcome;
use crate::messages_call::{CallFailure, MessagesCallError};
use crate::routing::cooldown_policy::tests::listener::routed_state;
use crate::state::ServerState;
use crate::stream_chunks::StreamItem;

const ANSWER: &str = r#"{"id":"chatcmpl-oracle","object":"chat.completion","created":1700000000,"model":"oracle-model","choices":[{"index":0,"message":{"role":"assistant","content":"Hello!"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7}}"#;
const JSON_HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];
const HELLO: &str = r#"[{"role":"user","content":"hi"}]"#;

// alpha and beta run the same deployment model on the same upstream, each with its own id
fn two_groups(upstream: SocketAddr) -> Arc<ServerState> {
    routed_state(&format!(
        "model_list:\n  - model_name: alpha\n    model_info: {{id: alpha-one}}\n    litellm_params: {{model: openai/oracle-model, api_base: 'http://{upstream}/v1', api_key: oracle-key}}\n  - model_name: beta\n    model_info: {{id: beta-one}}\n    litellm_params: {{model: openai/oracle-model, api_base: 'http://{upstream}/v1', api_key: oracle-key}}\nrouter_settings:\n  num_retries: 0\n"
    ))
}

fn unreachable_groups() -> Arc<ServerState> {
    two_groups(SocketAddr::from(([127, 0, 0, 1], 9)))
}

fn batch_over(state: &Arc<ServerState>) -> RouterBatch {
    RouterBatch {
        calls: Arc::new(router_calls(state).unwrap()),
        logging: None,
        views: Arc::clone(&state.shared.router_views),
    }
}

fn data(model: Option<&str>, messages: &str) -> JsonMap {
    let mut fields = JsonMap::new();
    if let Some(name) = model {
        fields.insert("model".to_owned(), JsonValue::from(name));
    }
    fields.insert(
        "messages".to_owned(),
        serde_json::from_str(messages).unwrap(),
    );
    fields
}

fn answered_message(answer: &BatchAnswer) -> &JsonMap {
    let BatchAnswer::Answer(MessagesOutcome::Message { body, .. }) = answer else {
        panic!("the slot should hold an answered message");
    };
    body
}

#[tokio::test]
async fn a_fastest_call_naming_an_unknown_group_answers_the_other_group_stamped() {
    let upstream = serve(reply("200 OK", &JSON_HEADERS, ANSWER), Duration::ZERO).unwrap();
    let state = two_groups(upstream.address);
    let handle = logging(0.0_f64);
    let batch = RouterBatch {
        logging: Some(handle.clone()),
        ..batch_over(&state)
    };
    let outcome = batch
        .fastest_response(data(Some("nope,alpha"), HELLO))
        .await
        .unwrap();
    let MessagesOutcome::Message { body, hidden } = outcome else {
        panic!("a non-streaming winner answers a message");
    };
    assert_eq!(body.get("id"), Some(&JsonValue::from("chatcmpl-oracle")));
    assert!(!body.contains_key("_hidden_params"));
    assert_eq!(
        hidden.get("fastest_response_batch_completion"),
        Some(&JsonValue::Bool(true))
    );
    let group = hidden
        .get("additional_headers")
        .and_then(|headers| headers.get("x-litellm-model-group"));
    assert_eq!(group, Some(&JsonValue::from("alpha")));
    let logged = handle.state.lock().unwrap().litellm_params.clone();
    let Some(Json::Object(model_info)) = logged.get("model_info") else {
        panic!("the request's logging handle records the deployment it ran on");
    };
    assert_eq!(
        model_info.get("id"),
        Some(&Json::Text("alpha-one".to_owned()))
    );
    upstream.finish().unwrap();
}

#[tokio::test]
async fn a_fastest_call_whose_every_group_fails_answers_all_tasks_failed() {
    let state = unreachable_groups();
    let Err(MessagesCallError::Call(failure)) = batch_over(&state)
        .fastest_response(data(Some("nope,other"), HELLO))
        .await
    else {
        panic!("no group can answer");
    };
    assert_eq!(failure.status, Some(500));
    assert_eq!(failure.message, "All tasks failed");
}

#[rstest]
#[case::known(
    r#"{"model_id":"beta-one"}"#,
    r#"{"model_id":"beta-one","additional_headers":{"x-litellm-model-group":"beta"}}"#
)]
#[case::kept_headers(
    r#"{"model_id":"alpha-one","additional_headers":{"x-up":"1"}}"#,
    r#"{"model_id":"alpha-one","additional_headers":{"x-up":"1","x-litellm-model-group":"alpha"}}"#
)]
#[case::headers_not_an_object(
    r#"{"model_id":"alpha-one","additional_headers":"x"}"#,
    r#"{"model_id":"alpha-one","additional_headers":"x"}"#
)]
#[case::unknown_id(r#"{"model_id":"gone"}"#, r#"{"model_id":"gone"}"#)]
#[case::id_not_text(r#"{"model_id":7}"#, r#"{"model_id":7}"#)]
#[case::no_id(r#"{"api_base":null}"#, r#"{"api_base":null}"#)]
#[tokio::test]
async fn the_winner_is_stamped_with_the_group_its_deployment_belongs_to(
    #[case] hidden: &str,
    #[case] stamped: &str,
) {
    let state = unreachable_groups();
    let mut fields: JsonMap = serde_json::from_str(hidden).unwrap();
    stamp_group(&mut fields, &state.shared.router_views);
    assert_eq!(fields, serde_json::from_str::<JsonMap>(stamped).unwrap());
}

#[tokio::test]
async fn a_list_call_answers_in_model_order_with_a_failed_object_for_an_unknown_group() {
    let upstream = serve(reply("200 OK", &JSON_HEADERS, ANSWER), Duration::ZERO).unwrap();
    let state = two_groups(upstream.address);
    let models = vec!["nope".to_owned(), "alpha".to_owned()];
    let answers = batch_over(&state)
        .batch_completion(models, data(None, HELLO))
        .await
        .unwrap();
    let BatchAnswers::Single(items) = answers else {
        panic!("one message list answers one item per model");
    };
    let [failed, answered] = items.as_slice() else {
        panic!("two models answer two items, got {}", items.len());
    };
    let BatchAnswer::Failed(fields) = failed else {
        panic!("the unknown group keeps its failure in its slot");
    };
    let mut attributes = fields.clone();
    let message = attributes.remove("message");
    assert!(
        message
            .as_ref()
            .and_then(JsonValue::as_str)
            .is_some_and(|text| text.contains("model=nope")),
        "{message:?}"
    );
    // vars() of the router's BadRequestError, without httpx's response and request
    let expected = r#"{"status_code":400,"model":"nope","llm_provider":"","litellm_debug_info":null,"max_retries":null,"num_retries":null,"body":null,"code":null,"request_id":null,"param":null,"type":null}"#;
    assert_eq!(
        attributes,
        serde_json::from_str::<JsonMap>(expected).unwrap()
    );
    assert_eq!(
        answered_message(answered).get("id"),
        Some(&JsonValue::from("chatcmpl-oracle"))
    );
    let sent = upstream.finish().unwrap();
    assert!(
        sent.body.contains(r#""model":"oracle-model""#),
        "{}",
        sent.body
    );
}

#[tokio::test]
async fn a_list_of_message_lists_answers_one_list_per_message_list() {
    let answer = reply("200 OK", &JSON_HEADERS, ANSWER);
    let upstream = serve_each(vec![answer.clone(), answer]).unwrap();
    let state = two_groups(upstream.address);
    let lists = r#"[[{"role":"user","content":"hi"}],[{"role":"user","content":"yo"}]]"#;
    let answers = batch_over(&state)
        .batch_completion(vec!["alpha".to_owned()], data(None, lists))
        .await
        .unwrap();
    let BatchAnswers::Grouped(groups) = answers else {
        panic!("a list of message lists answers one list per message list");
    };
    let objects: Vec<Vec<Option<&JsonValue>>> = groups
        .iter()
        .map(|group| {
            group
                .iter()
                .map(|item| answered_message(item).get("object"))
                .collect()
        })
        .collect();
    let chat = JsonValue::from("chat.completion");
    assert_eq!(objects, vec![vec![Some(&chat)], vec![Some(&chat)]]);
    assert_eq!(upstream.finish().unwrap().len(), 2);
}

#[test]
fn a_failed_item_names_the_deployment_and_leaves_out_the_attributes_it_never_set() {
    let error = GenericError::Failed(Box::new(GenericFailure {
        cause: FailureCause::Class(plain_error("boom")),
        failed_deployment_id: Some("dep-1".to_owned()),
        retry_skip_deployment_id: None,
        response_headers: None,
    }));
    let item = failed_item(&error);
    assert_eq!(
        item.get("failed_deployment_id"),
        Some(&JsonValue::from("dep-1"))
    );
    assert_eq!(item.get("message"), Some(&JsonValue::from("boom")));
    assert_eq!(item.get("status_code"), Some(&JsonValue::from(500_u16)));
    assert!(!item.contains_key("type"));
    assert!(!item.contains_key("param"));
}

#[test]
fn a_router_failure_keeps_its_cooldown_timeout_and_provider_headers() {
    let mut error = RouterError::from(plain_error("busy"));
    error.no_deployment = Some(Box::new(NoDeploymentFacts {
        error_type: "rate_limit_error".to_owned(),
        cooldown_time: 12.5_f64,
    }));
    error.timeout = Some(Box::new(serde_json::from_str::<Json>("7.5").unwrap()));
    let headers = ResponseHeaders(IndexMap::from([("x-up".to_owned(), "1".to_owned())]));
    error.response_headers = Some(Box::new(headers.clone()));
    let MessagesCallError::Call(failure) = router_failure(error) else {
        panic!("a router error answers a call failure");
    };
    let CallFailure {
        cooldown,
        timeout,
        provider_headers,
        ..
    } = *failure;
    assert_eq!(cooldown, Some(12.5_f64));
    assert_eq!(timeout, Some(7.5_f64));
    assert_eq!(provider_headers, Some(Box::new(headers)));
}

#[test]
fn a_router_failure_without_facts_keeps_no_cooldown_or_timeout() {
    let mut error = RouterError::from(plain_error("busy"));
    error.timeout = Some(Box::new(Json::Text("soon".to_owned())));
    let MessagesCallError::Call(failure) = router_failure(error) else {
        panic!("a router error answers a call failure");
    };
    assert_eq!(failure.cooldown, None);
    assert_eq!(failure.timeout, None);
}

struct ScriptedStream {
    chunks: VecDeque<Result<Option<Json>, RouterError>>,
    closed: Arc<AtomicBool>,
}

#[async_trait]
impl RouterStream for ScriptedStream {
    async fn next_chunk(&mut self) -> Result<Option<Json>, RouterError> {
        self.chunks.pop_front().unwrap_or(Ok(None))
    }

    async fn close(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    fn hidden_params(&self) -> JsonObject {
        JsonObject::from([("model_id".to_owned(), Json::Text("dep-1".to_owned()))])
    }
}

fn scripted(chunks: Vec<Result<Option<Json>, RouterError>>) -> (AsyncAnswer, Arc<AtomicBool>) {
    let closed = Arc::new(AtomicBool::new(false));
    let stream = ScriptedStream {
        chunks: VecDeque::from(chunks),
        closed: Arc::clone(&closed),
    };
    (AsyncAnswer::Stream(Box::new(stream)), closed)
}

fn chunk(text: &str) -> Result<Option<Json>, RouterError> {
    Ok(Some(serde_json::from_str(text).unwrap()))
}

async fn streamed(answer: AsyncAnswer) -> (Vec<Result<StreamItem, String>>, JsonMap) {
    let MessagesOutcome::Stream { source, hidden } = router_answer(answer).await.unwrap() else {
        panic!("a router stream answers a stream");
    };
    let items = source
        .items
        .map(|item| item.map_err(|failure| failure.message))
        .collect()
        .await;
    (items, hidden)
}

#[tokio::test]
async fn a_router_stream_skips_null_chunks_takes_hidden_params_off_and_closes_at_its_end() {
    let (answer, closed) = scripted(vec![
        Ok(Some(Json::Null)),
        chunk(r#"{"id":"s","_hidden_params":{"model_id":"x"}}"#),
    ]);
    let (items, hidden) = streamed(answer).await;
    let [Ok(StreamItem::Chunk(only))] = items.as_slice() else {
        panic!("one chunk object, got {items:?}");
    };
    assert_eq!(only.body.get("id"), Some(&Json::Text("s".to_owned())));
    assert!(!only.body.contains_key("_hidden_params"));
    assert_eq!(
        only.hidden.get("model_id"),
        Some(&Json::Text("x".to_owned()))
    );
    assert_eq!(hidden.get("model_id"), Some(&JsonValue::from("dep-1")));
    assert!(closed.load(Ordering::SeqCst));
}

#[rstest]
#[case::not_an_object(
    chunk(r#""text""#),
    "the router stream answered a chunk that is no JSON object"
)]
#[case::failed_read(Err(RouterError::from("read failed")), "read failed")]
#[tokio::test]
async fn a_router_stream_ends_on_a_bad_chunk_and_closes(
    #[case] bad: Result<Option<Json>, RouterError>,
    #[case] message: &str,
) {
    let (answer, closed) = scripted(vec![bad, chunk(r#"{"id":"never"}"#)]);
    let (items, _hidden) = streamed(answer).await;
    assert_eq!(items, vec![Err(message.to_owned())]);
    assert!(closed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn a_router_response_answers_a_message_without_its_hidden_params() {
    let body: Json =
        serde_json::from_str(r#"{"id":"c1","_hidden_params":{"model_id":"dep-1"}}"#).unwrap();
    let outcome = router_answer(AsyncAnswer::Response(Box::new(body)))
        .await
        .unwrap();
    let MessagesOutcome::Message {
        body: fields,
        hidden,
    } = outcome
    else {
        panic!("a response answers a message");
    };
    assert_eq!(fields.get("id"), Some(&JsonValue::from("c1")));
    assert!(!fields.contains_key("_hidden_params"));
    assert_eq!(hidden.get("model_id"), Some(&JsonValue::from("dep-1")));
}
