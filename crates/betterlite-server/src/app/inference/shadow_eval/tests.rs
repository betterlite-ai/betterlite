#![cfg(test)]

mod leg_logging;
mod support;

use std::collections::BTreeMap;

use axum::http::StatusCode;
use betterlite_models::decisions::Json;
use betterlite_server_inference::judge_targets::call::JudgeCall;
use betterlite_server_inference::judge_targets::sdk::JudgeSdk as _;
use betterlite_server_inference::shadow_calls::{ShadowCall, ShadowRouterProvider as _};
use betterlite_server_inference::shadow_eval_logger::traits::ShadowRouterAliases as _;
use indexmap::IndexMap;
use rstest::rstest;

use self::support::{
    ANSWER, CHUNKS, KEY_FAILURE, ROUTER_BASES, Reply, SDK_BASES, SERVER_FAILURE, STREAM_TYPE,
    bare_state, json, json_reply, routed_state, upstream,
};
use super::judges::judge_sdk;
use super::router_shadow::shadow_arguments;
use super::shadow_routers;
use crate::app::inference::router_completion::tests::install_router;

const UNUSED_BASE: &str = "http://127.0.0.1:1/v1";

fn identity() -> IndexMap<String, Json> {
    IndexMap::from([(
        String::from("user_api_key_hash"),
        Json::Text(String::from("shadowed-key")),
    )])
}

fn sampling() -> IndexMap<String, Json> {
    IndexMap::from([(String::from("temperature"), json("0.2"))])
}

fn shadow_call(
    metadata: &mut IndexMap<String, Json>,
    params: IndexMap<String, Json>,
) -> ShadowCall<'_> {
    ShadowCall {
        model: "chat",
        messages: vec![json(r#"{"role":"user","content":"hi"}"#)],
        metadata,
        num_retries: 0,
        fallbacks: Vec::new(),
        params,
    }
}

fn judge_call(model: &str, fallbacks: Option<Vec<Json>>) -> JudgeCall {
    JudgeCall {
        model: model.to_owned(),
        messages: vec![json(r#"{"role":"user","content":"judge"}"#)],
        num_retries: 0,
        fallbacks,
        drop_params: true,
        params: IndexMap::from([
            (String::from("temperature"), json("0")),
            (String::from("max_tokens"), json("64")),
        ]),
    }
}

fn answer_id(body: &Json) -> Option<&Json> {
    let Json::Object(fields) = body else {
        return None;
    };
    fields.get("id")
}

fn names(arguments: &IndexMap<String, Json>) -> Vec<&str> {
    arguments.keys().map(String::as_str).collect()
}

#[tokio::test]
async fn shadow_routers_answer_none_until_a_router_is_installed() {
    let state = bare_state(&ROUTER_BASES, UNUSED_BASE);
    let routers = shadow_routers(&state).unwrap();
    assert!(routers.shadow_router().is_none());
    assert!(routers.judge_router().is_none());
    assert!(routers.model_group_aliases().is_empty());
    assert!(install_router(&state, false));
    assert!(routers.shadow_router().is_some());
    assert!(routers.judge_router().is_some());
    assert!(!routers.model_group_aliases().is_empty());
}

#[tokio::test]
async fn shadow_routers_resolve_the_model_group_aliases() {
    let state = routed_state(UNUSED_BASE);
    let routers = shadow_routers(&state).unwrap();
    assert_eq!(
        routers.model_group_aliases(),
        BTreeMap::from([
            (String::from("fast"), String::from("chat")),
            (String::from("smart"), String::from("chat")),
        ])
    );
}

#[test]
fn shadow_routers_shadow_arguments_keep_the_keyword_order() {
    let mut metadata = identity();
    let arguments = shadow_arguments(shadow_call(&mut metadata, sampling())).unwrap();
    assert_eq!(
        names(&arguments),
        [
            "model",
            "messages",
            "metadata",
            "num_retries",
            "fallbacks",
            "temperature"
        ]
    );
    assert_eq!(arguments["model"], Json::Text(String::from("chat")));
    assert_eq!(arguments["metadata"], Json::Object(identity()));
    assert_eq!(arguments["num_retries"], json("0"));
    assert_eq!(arguments["fallbacks"], Json::List(Vec::new()));
}

#[rstest]
#[case::fallbacks("fallbacks")]
#[case::retries("num_retries")]
fn shadow_routers_shadow_arguments_refuse_a_repeated_keyword(#[case] name: &str) {
    let mut metadata = identity();
    let params = IndexMap::from([(name.to_owned(), json("3"))]);
    let error = shadow_arguments(shadow_call(&mut metadata, params)).unwrap_err();
    assert_eq!(error.class, "TypeError");
    assert!(error.location.is_none());
    assert!(error.message.contains(&format!("'{name}'")));
}

#[tokio::test]
async fn shadow_routers_shadow_call_returns_the_upstream_body() {
    let provider = upstream(json_reply(StatusCode::OK, ANSWER)).await;
    let state = routed_state(&provider.base);
    let shadow = shadow_routers(&state).unwrap().shadow_router().unwrap();
    let mut metadata = identity();
    let body = shadow
        .acompletion(shadow_call(&mut metadata, sampling()))
        .await
        .unwrap();
    assert_eq!(answer_id(&body), Some(&Json::Text(String::from("answer"))));
    assert_eq!(metadata, identity());
    let seen = provider.requests().await;
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].authorization, "Bearer fixture-key");
    assert_eq!(seen[0].body["model"], Json::Text(String::from("gpt-4o")));
    assert_eq!(seen[0].body["temperature"], json("0.2"));
}

#[tokio::test]
async fn shadow_routers_shadow_failure_is_not_retried() {
    let failing = json_reply(StatusCode::INTERNAL_SERVER_ERROR, SERVER_FAILURE);
    let provider = upstream(failing).await;
    let state = routed_state(&provider.base);
    let shadow = shadow_routers(&state).unwrap().shadow_router().unwrap();
    let mut metadata = identity();
    let error = shadow
        .acompletion(shadow_call(&mut metadata, sampling()))
        .await
        .unwrap_err();
    assert_eq!(error.class, "InternalServerError");
    assert!(error.location.is_none());
    assert!(!error.message.is_empty());
    assert_eq!(provider.requests().await.len(), 1);
}

#[tokio::test]
async fn shadow_routers_shadow_stream_answer_is_an_error() {
    let streaming = Reply {
        status: StatusCode::OK,
        content_type: STREAM_TYPE,
        body: CHUNKS,
    };
    let provider = upstream(streaming).await;
    let state = routed_state(&provider.base);
    let shadow = shadow_routers(&state).unwrap().shadow_router().unwrap();
    let mut metadata = identity();
    let params = IndexMap::from([(String::from("stream"), Json::Bool(true))]);
    let error = shadow
        .acompletion(shadow_call(&mut metadata, params))
        .await
        .unwrap_err();
    assert_eq!(error.class, "Exception");
    assert_eq!(error.message, "the shadow router call answered a stream");
    assert_eq!(provider.requests().await.len(), 1);
}

#[tokio::test]
async fn shadow_routers_judge_router_resolves_the_group_models() {
    let state = routed_state(UNUSED_BASE);
    let judge = shadow_routers(&state).unwrap().judge_router().unwrap();
    assert_eq!(
        judge.resolved_litellm_models("chat", None),
        [
            String::from("openai/gpt-4o"),
            String::from("openai/gpt-4o-mini")
        ]
    );
    assert!(
        judge
            .resolved_litellm_models("unserved-judge", None)
            .is_empty()
    );
}

#[tokio::test]
async fn shadow_routers_judge_router_returns_the_upstream_answer() {
    let provider = upstream(json_reply(StatusCode::OK, ANSWER)).await;
    let state = routed_state(&provider.base);
    let judge = shadow_routers(&state).unwrap().judge_router().unwrap();
    let body = judge
        .acompletion(judge_call("chat", Some(Vec::new())))
        .await
        .unwrap();
    assert_eq!(answer_id(&body), Some(&Json::Text(String::from("answer"))));
    let seen = provider.requests().await;
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].body["model"], Json::Text(String::from("gpt-4o")));
}

#[rstest]
#[case::router(
    Some(Vec::new()),
    &["model", "messages", "num_retries", "fallbacks", "drop_params", "temperature", "max_tokens"]
)]
#[case::sdk(
    None,
    &["model", "messages", "num_retries", "drop_params", "temperature", "max_tokens"]
)]
fn shadow_routers_judge_arguments_send_fallbacks_only_when_held(
    #[case] fallbacks: Option<Vec<Json>>,
    #[case] expected: &[&str],
) {
    let arguments = judge_call("openai/gpt-4o", fallbacks).arguments().unwrap();
    assert_eq!(names(&arguments), expected);
    assert_eq!(arguments["drop_params"], Json::Bool(true));
}

#[test]
fn shadow_routers_judge_arguments_refuse_a_repeated_keyword() {
    let mut call = judge_call("openai/gpt-4o", None);
    call.params
        .insert(String::from("drop_params"), Json::Bool(false));
    let error = call.arguments().unwrap_err();
    assert_eq!(error.name, "drop_params");
}

#[tokio::test]
async fn shadow_routers_sdk_judge_reaches_the_public_model() {
    let provider = upstream(json_reply(StatusCode::OK, ANSWER)).await;
    let state = bare_state(&SDK_BASES, &provider.base);
    let body = judge_sdk(&state)
        .unwrap()
        .acompletion(judge_call("openai/gpt-4o", None))
        .await
        .unwrap();
    assert_eq!(answer_id(&body), Some(&Json::Text(String::from("answer"))));
    let seen = provider.requests().await;
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].authorization, "Bearer fixture-key");
    assert_eq!(seen[0].body["model"], Json::Text(String::from("gpt-4o")));
    assert!(!seen[0].body.contains_key("fallbacks"));
}

#[tokio::test]
async fn shadow_routers_sdk_judge_reports_an_upstream_rejection() {
    let rejecting = json_reply(StatusCode::UNAUTHORIZED, KEY_FAILURE);
    let provider = upstream(rejecting).await;
    let state = bare_state(&SDK_BASES, &provider.base);
    let error = judge_sdk(&state)
        .unwrap()
        .acompletion(judge_call("openai/gpt-4o", None))
        .await
        .unwrap_err();
    assert!(!error.message.is_empty());
    assert!(!error.message.contains("fixture-key"));
    assert_eq!(provider.requests().await.len(), 1);
}
