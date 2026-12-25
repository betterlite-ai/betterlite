#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::PoisonError;
use std::sync::atomic::Ordering;

use betterlite_config::loader::ConfigLoader;
use betterlite_core::api::user_router_ports::UserConfigRefusal;
use betterlite_models::decisions::Json;
use rstest::rstest;

use super::{UserRouter, UserRouterSource};
use crate::routes::tests::state_for;

const PROXY_CONFIG: &str = "model_list:\n  - model_name: proxy-model\n    model_info:\n      id: proxy-one\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: http://127.0.0.1:1/v1\n      api_key: proxy-key\n";
const USER_ROW: &str = r#"{"model_name":"user-model","model_info":{"id":"user-one"},"litellm_params":{"model":"openai/gpt-4o-mini","api_base":"http://127.0.0.1:1/v1","api_key":"user-key"}}"#;

fn source() -> UserRouterSource {
    let loader = ConfigLoader {
        lookup: BTreeMap::new(),
    };
    UserRouterSource {
        state: state_for(&loader.load(PROXY_CONFIG).unwrap()),
    }
}

fn user_config(text: &str) -> Json {
    serde_json::from_str::<Json>(text).unwrap()
}

fn model_names(built: &UserRouter) -> Vec<String> {
    let router = built.router.get().unwrap();
    let catalog = router
        .catalog
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    catalog.model_names.iter().cloned().collect()
}

#[tokio::test]
async fn a_key_outside_the_router_arguments_is_dropped() {
    let config =
        format!(r#"{{"model_list":[{USER_ROW}],"not_a_router_argument":{{"nested":true}}}}"#);
    let built = source().build(user_config(&config)).await.unwrap();
    assert_eq!(model_names(&built), vec!["user-model".to_owned()]);
}

#[tokio::test]
async fn a_router_without_model_list_holds_no_deployment() {
    let built = source().build(user_config("{}")).await.unwrap();
    assert!(model_names(&built).is_empty());
}

#[rstest]
#[case::nested_row_key(
    r#"{"model_list":[{"model_name":"user-model","litellm_params":{"model":"openai/gpt-4o-mini","api_key":"os.environ/OPENAI_API_KEY"}}]}"#,
    None
)]
#[case::router_setting(r#"{"num_retries":"os.environ/RETRIES"}"#, None)]
#[case::redis_host(r#"{"redis_host":"10.0.0.1"}"#, Some("redis_host"))]
#[case::cache_kwargs(r#"{"cache_kwargs":{"ssl":true}}"#, Some("cache_kwargs"))]
#[case::not_an_object(r#"["model_list"]"#, Some("user_config"))]
#[case::cache_responses_text(r#"{"cache_responses":"yes"}"#, Some("cache_responses"))]
#[tokio::test]
async fn refuse_invalid_config(#[case] config: &str, #[case] param: Option<&str>) {
    let refused = source().build(user_config(config)).await.err().unwrap();
    match refused {
        UserConfigRefusal::Invalid {
            message: _,
            param: named,
        } => assert_eq!(named.as_deref(), param),
        UserConfigRefusal::Build(message) => panic!("not a 400: {message}"),
    }
}

#[tokio::test]
async fn refuse_environment_reference_with_the_health_route_message() {
    let config = r#"{"model_list":[{"model_name":"user-model","litellm_params":{"model":"openai/gpt-4o-mini","api_key":"os.environ/OPENAI_API_KEY"}}]}"#;
    let refused = source().build(user_config(config)).await.err().unwrap();
    assert_eq!(
        refused.to_string(),
        "Environment variable references are not permitted in request parameters."
    );
    assert_eq!(refused.status(), 400);
}

#[tokio::test]
async fn refuse_a_null_redis_argument_is_its_default() {
    let config = format!(r#"{{"model_list":[{USER_ROW}],"redis_host":null,"redis_url":null}}"#);
    let built = source().build(user_config(&config)).await.unwrap();
    assert_eq!(model_names(&built), vec!["user-model".to_owned()]);
}

#[tokio::test]
async fn refuse_cache_responses_without_a_proxy_cache_installs_none() {
    let users = source();
    let config = format!(r#"{{"model_list":[{USER_ROW}],"cache_responses":true}}"#);
    let built = users.build(user_config(&config)).await.unwrap();
    let router = built.router.get().unwrap();
    assert!(!router.cache_responses.load(Ordering::SeqCst));
    assert!(users.state.shared.response_cache.get().is_none());
}
