#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_core::api::user_router_ports::UserConfigRefusal;
use betterlite_core::routes::CallType;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::decisions::Json;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_completion::types::{AsyncAnswer, AttemptScope};
use betterlite_sdk::router_generic::ANTHROPIC_MESSAGES;
use betterlite_sdk::router_passthrough::ALLM_PASSTHROUGH_ROUTE;
use betterlite_server_management::python_hooks::PythonHooks;
use rstest::rstest;

use super::{UserRouter, UserRouterSource};
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_completion::router_completion;
use crate::app::inference::router_completion::tests::cooldown_selection::cool;
use crate::app::inference::router_completion::tests::state_from;
use crate::server::chat_setup::legacy_providers::LegacyProviders;
use crate::server::shared_state::shared;
use crate::state::ServerState;

const ANSWER: &str = r#"{"id":"answer","model":"gpt-4o","object":"chat.completion","created":1,"choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}]}"#;
const CUSTOM_ANSWER: &str = r#"{"data":[{"output":["hello"]}]}"#;
const RATE_LIMITED: &str = r#"{"error":{"message":"slow down","type":"rate_limit_error"}}"#;
const UNREACHABLE: &str = "127.0.0.1:1";
// the unsupported row LiteLLM's Router refuses before adding deployments unless ignore_invalid_deployments is set
const UNSUPPORTED_ROW: &str = r#"{"model_name":"unsupported-model","model_info":{"id":"user-aleph"},"litellm_params":{"model":"aleph_alpha/luminous-base-control","custom_llm_provider":"aleph_alpha","api_base":"http://127.0.0.1:1/complete","api_key":"user-key"}}"#;
// a proxy config whose global base startup records in its process-wide legacy settings, keyed by proxy-one
const LEGACY_PROXY_CONFIG: &str = "litellm_settings:\n  api_base: http://127.0.0.1:1/proxy-global\nmodel_list:\n  - model_name: proxy-model\n    model_info:\n      id: proxy-one\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: http://127.0.0.1:1/v1\n      api_key: proxy-key\n";
const KEYLESS_PROXY_CONFIG: &str = "litellm_settings:\n  aleph_alpha_key: proxy-aleph-key\nmodel_list:\n  - model_name: proxy-model\n    model_info:\n      id: proxy-keyless\n    litellm_params:\n      model: aleph_alpha/luminous-base-control\n      custom_llm_provider: aleph_alpha\n      api_base: http://127.0.0.1:1/complete\n";

// config.yaml sends OpenAI rows to the chat bridge, since the router's messages call has no Responses API leg
fn proxy_config(address: &str) -> String {
    format!(
        "litellm_settings:\n  use_chat_completions_url_for_anthropic_messages: true\nmodel_list:\n  - model_name: proxy-model\n    model_info:\n      id: proxy-one\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: http://{address}/v1\n      api_key: proxy-key\nrouter_settings:\n  routing_strategy: simple-shuffle\n  num_retries: 0\n  allowed_fails: 0\n"
    )
}

// a proxy whose config.yaml router is installed, as startup leaves it
fn installed(state: Arc<ServerState>) -> UserRouterSource {
    let construction = RouterConstruction::default();
    let installed = state
        .shared
        .router
        .install_from_config(&state.config, false, construction);
    assert!(installed.unwrap());
    UserRouterSource { state }
}

fn source_at(address: &str) -> UserRouterSource {
    let environment = BTreeMap::from([
        (String::from("INITIAL_RETRY_DELAY"), String::from("0")),
        (String::from("MAX_RETRY_DELAY"), String::from("0")),
        (String::from("JITTER"), String::from("0")),
    ]);
    installed(state_from(&proxy_config(address), &environment))
}

// the proxy with the legacy settings and configured flags startup's LegacyProviders::load gives its config.yaml rows
async fn legacy_source(config: &str) -> UserRouterSource {
    let environment = BTreeMap::new();
    let proxy = state_from(config, &environment);
    let executor = &proxy.executor;
    let model_cost = Arc::clone(&executor.model_cost);
    let mut memory = shared(model_cost, executor.client.clone(), environment.clone()).unwrap();
    let hooks = PythonHooks::new(None);
    let loaded = LegacyProviders::load(&proxy.config, &executor.deployments, &environment, &hooks);
    memory.legacy_providers = Arc::new(loaded.await.unwrap());
    let state = ServerState::new(&proxy.config, Arc::clone(executor), Arc::new(memory));
    installed(Arc::new(state))
}

fn source() -> UserRouterSource {
    source_at(UNREACHABLE)
}

fn user_row(address: &str, id: &str) -> String {
    format!(
        r#"{{"model_name":"user-model","model_info":{{"id":"{id}"}},"litellm_params":{{"model":"openai/gpt-4o","api_base":"http://{address}/v1","api_key":"user-key"}}}}"#
    )
}

fn regex_row(address: &str, id: &str, patterns: &str) -> String {
    format!(
        r#"{{"model_name":"user-model","model_info":{{"id":"{id}"}},"litellm_params":{{"model":"openai/gpt-4o","api_base":"http://{address}/v1","api_key":"user-key","tag_regex":{patterns}}}}}"#
    )
}

fn user_config(text: &str) -> Json {
    serde_json::from_str::<Json>(text).unwrap()
}

fn chat_request(model: &str) -> RequestMap {
    let text = format!(r#"{{"model":"{model}","messages":[{{"role":"user","content":"hi"}}]}}"#);
    serde_json::from_str(&text).unwrap()
}

fn answering() -> Serving {
    let headers = [("content-type", "application/json")];
    serve(reply("200 OK", &headers, ANSWER), Duration::ZERO).unwrap()
}

fn model_names(built: &UserRouter) -> Vec<String> {
    let router = built.router.get().unwrap();
    let catalog = router
        .catalog
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    catalog.model_names.iter().cloned().collect()
}

// the one chat request the fixture took, with its header names lowercased for the bearer check
fn sent_head(upstream: Serving) -> String {
    let taken = upstream.finish().unwrap();
    assert_eq!(taken.line, "POST /v1/chat/completions HTTP/1.1");
    taken.head.to_lowercase()
}

#[tokio::test]
async fn a_user_row_is_called_with_its_own_key() {
    let upstream = answering();
    let address = upstream.address.to_string();
    let users = source_at(UNREACHABLE);
    let config = format!(r#"{{"model_list":[{}]}}"#, user_row(&address, "user-one"));
    let built = users.build(user_config(&config)).await.unwrap();
    let completion = &built.calls.completion;
    completion
        .acompletion(chat_request("user-model"), None, None)
        .await
        .unwrap();
    assert!(sent_head(upstream).contains("authorization: bearer user-key"));
}

#[tokio::test]
async fn a_mock_response_row_answers_without_an_upstream_request() {
    let upstream = answering();
    let config = format!(
        r#"{{"model_list":[{{"model_name":"mocked","model_info":{{"id":"mocked-one"}},"litellm_params":{{"model":"openai/gpt-4o","api_base":"http://{}/v1","api_key":"user-key","mock_response":"from the row"}}}}]}}"#,
        upstream.address
    );
    let built = source().build(user_config(&config)).await.unwrap();
    let answer = built
        .calls
        .completion
        .acompletion(chat_request("mocked"), None, None)
        .await
        .unwrap();
    let AsyncAnswer::Response(body) = answer else {
        panic!("the mock answered a stream");
    };
    assert!(
        serde_json::to_string(&body)
            .unwrap()
            .contains("from the row")
    );
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn a_model_only_config_yaml_lists_has_no_deployment() {
    let upstream = answering();
    let users = source_at(&upstream.address.to_string());
    let config = format!(
        r#"{{"model_list":[{}]}}"#,
        user_row(UNREACHABLE, "user-one")
    );
    let built = users.build(user_config(&config)).await.unwrap();
    let completion = &built.calls.completion;
    let answer = completion
        .acompletion(chat_request("proxy-model"), None, None)
        .await;
    let Err(_refused) = answer else {
        panic!("the user router answered a proxy model");
    };
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn a_key_outside_the_router_arguments_is_dropped() {
    let config = format!(
        r#"{{"model_list":[{}],"not_a_router_argument":{{"nested":true}}}}"#,
        user_row(UNREACHABLE, "user-one")
    );
    let built = source().build(user_config(&config)).await.unwrap();
    assert_eq!(model_names(&built), vec!["user-model".to_owned()]);
}

#[tokio::test]
async fn a_router_without_model_list_holds_no_deployment() {
    let built = source().build(user_config("{}")).await.unwrap();
    assert!(model_names(&built).is_empty());
}

#[tokio::test]
async fn the_user_router_keeps_its_own_cooldowns() {
    let upstream = answering();
    let address = upstream.address.to_string();
    let users = source_at(UNREACHABLE);
    // the proxy cools its row; the user's row of the same id must still be picked and called
    cool(&users.state, "proxy-one", 30.0_f64).await;
    let config = format!(r#"{{"model_list":[{}]}}"#, user_row(&address, "proxy-one"));
    let built = users.build(user_config(&config)).await.unwrap();
    let completion = &built.calls.completion;
    completion
        .acompletion(chat_request("user-model"), None, None)
        .await
        .unwrap();
    assert!(sent_head(upstream).contains("authorization: bearer user-key"));
}

#[tokio::test]
async fn a_cooldown_the_user_router_sets_leaves_the_proxy_router_alone() {
    let limited = serve(
        reply(
            "429 Too Many Requests",
            &[("content-type", "application/json")],
            RATE_LIMITED,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let upstream = answering();
    let users = source_at(&upstream.address.to_string());
    let row = user_row(&limited.address.to_string(), "proxy-one");
    let config = format!(r#"{{"model_list":[{row}],"num_retries":0,"allowed_fails":0}}"#);
    let built = users.build(user_config(&config)).await.unwrap();
    let failed = built
        .calls
        .completion
        .acompletion(chat_request("user-model"), None, None)
        .await;
    let Err(_refused) = failed else {
        panic!("the rate limited row answered");
    };
    assert!(sent_head(limited).contains("authorization: bearer user-key"));
    // the user router cooled proxy-one in its own service, so the proxy still calls its own row of that id
    let proxy = router_completion(&users.state).unwrap().completion;
    proxy
        .acompletion(chat_request("proxy-model"), None, None)
        .await
        .unwrap();
    assert!(sent_head(upstream).contains("authorization: bearer proxy-key"));
}

#[tokio::test]
async fn the_user_router_drops_with_the_last_handle() {
    let built = source().build(user_config("{}")).await.unwrap();
    let router = Arc::downgrade(&built.router);
    let calls = Arc::downgrade(&built.calls);
    drop(built);
    assert!(router.upgrade().is_none());
    assert!(calls.upgrade().is_none());
}

#[rstest]
#[case::decisions(<&str>::from(CallType::Adecisions))]
#[case::systemone(<&str>::from(CallType::Asystemone))]
#[case::passthrough(ALLM_PASSTHROUGH_ROUTE)]
#[case::messages(ANTHROPIC_MESSAGES)]
#[case::unknown("not_a_call_type")]
#[tokio::test]
async fn the_user_router_knows_the_proxy_call_types(#[case] call_type: &str) {
    let users = source();
    let built = users.build(user_config("{}")).await.unwrap();
    let proxy = router_calls(&users.state).unwrap();
    let args: RequestMap = serde_json::from_str(r#"{"model":"absent-model"}"#).unwrap();
    let user_answer = built
        .calls
        .generic
        .dispatch_generic_call_type(call_type, args.clone(), &AttemptScope::default())
        .await;
    let proxy_answer = proxy
        .generic
        .dispatch_generic_call_type(call_type, args, &AttemptScope::default())
        .await;
    assert_eq!(
        matches!(user_answer, Err(GenericError::UnknownCallType(_))),
        matches!(proxy_answer, Err(GenericError::UnknownCallType(_)))
    );
    assert!(!Arc::ptr_eq(&built.calls.generic, &proxy.generic));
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
            message,
            param: named,
        } => assert_eq!(named.as_deref(), param, "{message}"),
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
async fn a_null_redis_argument_is_its_default() {
    let config = format!(
        r#"{{"model_list":[{}],"redis_host":null,"redis_url":null}}"#,
        user_row(UNREACHABLE, "user-one")
    );
    let built = source().build(user_config(&config)).await.unwrap();
    assert_eq!(model_names(&built), vec!["user-model".to_owned()]);
}

// the router calls a row reaches: the completion's ChatTarget, the generic anthropic_messages' chat bridge and agenerate_content's chat adapter
enum CallLeg {
    Completion,
    Messages,
    GenerateContent,
}

// one call to user-model on the leg, with the router's refusal as text
async fn call_leg(built: &UserRouter, leg: CallLeg) -> Result<(), String> {
    let calls = &built.calls;
    match leg {
        CallLeg::Completion => {
            let answer = calls
                .completion
                .acompletion(chat_request("user-model"), None, None);
            answer.await.map(drop).map_err(|error| error.to_string())
        }
        CallLeg::Messages => {
            let text = r#"{"model":"user-model","messages":[{"role":"user","content":"hi"}],"max_tokens":16}"#;
            let answer = calls
                .generic
                .anthropic_messages(serde_json::from_str(text).unwrap());
            answer.await.map(drop).map_err(|error| error.to_string())
        }
        CallLeg::GenerateContent => {
            let text =
                r#"{"model":"user-model","contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#;
            let call_type = <&str>::from(CallType::AgenerateContent);
            let scope = AttemptScope::default();
            let answer = calls.generic.dispatch_generic_call_type(
                call_type,
                serde_json::from_str(text).unwrap(),
                &scope,
            );
            answer.await.map(drop).map_err(|error| error.to_string())
        }
    }
}

#[rstest]
#[case::completion(CallLeg::Completion)]
#[case::messages(CallLeg::Messages)]
#[case::generate_content(CallLeg::GenerateContent)]
#[tokio::test]
async fn refuse_a_config_yaml_id_to_reach_the_proxy_key(#[case] leg: CallLeg) {
    let upstream = answering();
    let address = upstream.address.to_string();
    let users = source_at(&address);
    let config = format!(r#"{{"model_list":[{}]}}"#, user_row(&address, "proxy-one"));
    let built = users.build(user_config(&config)).await.unwrap();
    Box::pin(call_leg(&built, leg)).await.unwrap();
    let head = sent_head(upstream);
    assert!(head.contains("authorization: bearer user-key"), "{head}");
    assert!(!head.contains("proxy-key"), "{head}");
}

#[tokio::test]
async fn refuse_an_aleph_alpha_row_with_a_config_yaml_id_the_proxy_aleph_key() {
    let upstream = answering();
    let address = upstream.address.to_string();
    let row = UNSUPPORTED_ROW
        .replace("user-aleph", "proxy-keyless")
        .replace(UNREACHABLE, &address);
    let users = legacy_source(KEYLESS_PROXY_CONFIG).await;
    let legacy = &users.state.shared.legacy_providers;
    assert!(legacy.settings.dispatch.aleph_alpha_key.is_some());
    assert!(
        legacy
            .configured
            .get("proxy-keyless")
            .is_some_and(|flags| !flags.key)
    );
    let config = format!(r#"{{"model_list":[{row}]}}"#);
    let refusal = users.build(user_config(&config)).await.err().unwrap();
    assert_eq!(refusal.status(), 400_u16);
    assert!(
        refusal
            .to_string()
            .contains("Unsupported provider - aleph_alpha")
    );
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn reject_a_mixed_config_with_an_unsupported_provider() {
    let config = format!(
        r#"{{"model_list":[{},{}]}}"#,
        user_row(UNREACHABLE, "user-one"),
        UNSUPPORTED_ROW
    );
    let refused = source().build(user_config(&config)).await.err().unwrap();
    assert_eq!(refused.status(), 400_u16);
    let UserConfigRefusal::Invalid { message, param } = refused else {
        panic!("expected an invalid user configuration");
    };
    assert_eq!(param, None);
    assert!(
        message.contains("Unsupported provider - aleph_alpha"),
        "{message}"
    );
}

#[tokio::test]
async fn ignore_invalid_deployments_skips_an_unsupported_row() {
    let upstream = answering();
    let address = upstream.address.to_string();
    let users = source_at(UNREACHABLE);
    let config = format!(
        r#"{{"model_list":[{},{}],"ignore_invalid_deployments":true}}"#,
        user_row(&address, "user-one"),
        UNSUPPORTED_ROW
    );
    let built = users.build(user_config(&config)).await.unwrap();
    let snapshot = built.router.get().unwrap().catalog_snapshot();
    assert_eq!(snapshot.models.len(), 1_usize);
    assert_eq!(
        snapshot.models.first().and_then(DeploymentSpec::id),
        Some("user-one")
    );
    let completion = &built.calls.completion;
    completion
        .acompletion(chat_request("user-model"), None, None)
        .await
        .unwrap();
    assert!(sent_head(upstream).contains("authorization: bearer user-key"));
}

#[tokio::test]
async fn an_unprefixed_model_keeps_its_explicit_provider() {
    let upstream = answering();
    let address = upstream.address.to_string();
    let users = source_at(UNREACHABLE);
    let row = format!(
        r#"{{"model_name":"user-model","model_info":{{"id":"user-explicit"}},"litellm_params":{{"model":"gpt-4o","custom_llm_provider":"openai","api_base":"http://{address}/v1","api_key":"user-key"}}}}"#
    );
    let config = format!(r#"{{"model_list":[{row}]}}"#);
    let built = users.build(user_config(&config)).await.unwrap();
    let snapshot = built.router.get().unwrap().catalog_snapshot();
    assert_eq!(snapshot.models.len(), 1_usize);
    let spec = snapshot.models.first().unwrap();
    assert_eq!(spec.id(), Some("user-explicit"));
    assert_eq!(
        spec.litellm_params.get("custom_llm_provider"),
        Some(&Json::Text(String::from("openai")))
    );
    let completion = &built.calls.completion;
    completion
        .acompletion(chat_request("user-model"), None, None)
        .await
        .unwrap();
    assert!(sent_head(upstream).contains("authorization: bearer user-key"));
}

#[tokio::test]
async fn ignore_invalid_deployments_skips_a_recognizable_model_with_unsupported_provider() {
    let upstream = answering();
    let address = upstream.address.to_string();
    let users = source_at(UNREACHABLE);
    let row = format!(
        r#"{{"model_name":"user-model","model_info":{{"id":"user-aleph"}},"litellm_params":{{"model":"gpt-4o","custom_llm_provider":"aleph_alpha","api_base":"http://{UNREACHABLE}/v1","api_key":"user-key"}}}}"#
    );
    let config = format!(
        r#"{{"model_list":[{},{}],"ignore_invalid_deployments":true}}"#,
        user_row(&address, "user-one"),
        row
    );
    let built = users.build(user_config(&config)).await.unwrap();
    let snapshot = built.router.get().unwrap().catalog_snapshot();
    assert_eq!(snapshot.models.len(), 1_usize);
    assert_eq!(
        snapshot.models.first().and_then(DeploymentSpec::id),
        Some("user-one")
    );
    let completion = &built.calls.completion;
    completion
        .acompletion(chat_request("user-model"), None, None)
        .await
        .unwrap();
    assert!(sent_head(upstream).contains("authorization: bearer user-key"));
}

#[tokio::test]
async fn reject_an_unresolvable_model_with_a_bad_request() {
    let config = format!(
        r#"{{"model_list":[{}]}}"#,
        user_row(UNREACHABLE, "user-one")
    )
    .replace("openai/gpt-4o", "mystery-model");
    let refused = source().build(user_config(&config)).await.err().unwrap();
    assert_eq!(refused.status(), 400_u16);
    match refused {
        UserConfigRefusal::Invalid { message, param } => {
            assert_eq!(param, None);
            assert!(message.contains("litellm.BadRequestError"), "{message}");
        }
        UserConfigRefusal::Build(message) => panic!("not a 400: {message}"),
    }
}

#[tokio::test]
async fn reject_a_mixed_config_with_an_invalid_tag_regex() {
    let bad = regex_row(UNREACHABLE, "user-bad", r#"["["]"#);
    let config = format!(
        r#"{{"model_list":[{},{}]}}"#,
        regex_row(UNREACHABLE, "user-one", r#"["^ok$"]"#),
        bad
    );
    let refused = source().build(user_config(&config)).await.err().unwrap();
    assert_eq!(refused.status(), 400_u16);
    let UserConfigRefusal::Invalid { message, param } = refused else {
        panic!("expected an invalid user configuration");
    };
    assert_eq!(param, None);
    assert!(
        message.contains("Invalid regex in tag_regex for model 'user-model'"),
        "{message}"
    );
}

#[tokio::test]
async fn ignore_invalid_deployments_skips_an_invalid_tag_regex() {
    let bad = regex_row(UNREACHABLE, "user-bad", r#"["["]"#);
    let config = format!(
        r#"{{"model_list":[{},{}],"ignore_invalid_deployments":true}}"#,
        regex_row(UNREACHABLE, "user-one", r#"["^ok$"]"#),
        bad
    );
    let built = source().build(user_config(&config)).await.unwrap();
    let snapshot = built.router.get().unwrap().catalog_snapshot();
    assert_eq!(snapshot.models.len(), 1_usize);
    assert_eq!(
        snapshot.models.first().and_then(DeploymentSpec::id),
        Some("user-one")
    );
    assert_eq!(
        snapshot
            .models
            .first()
            .and_then(|spec| spec.litellm_params.get("tag_regex")),
        Some(&Json::List(vec![Json::Text(String::from("^ok$"))]))
    );
}

#[tokio::test]
async fn ignore_invalid_deployments_skips_an_unresolvable_model_before_the_executor() {
    let upstream = answering();
    let address = upstream.address.to_string();
    let users = source_at(UNREACHABLE);
    let row = format!(
        r#"{{"model_name":"user-mystery","model_info":{{"id":"user-mystery"}},"litellm_params":{{"model":"mystery-model","api_base":"http://{UNREACHABLE}/v1","api_key":"user-key"}}}}"#
    );
    let config = format!(
        r#"{{"model_list":[{},{}],"ignore_invalid_deployments":true}}"#,
        user_row(&address, "user-one"),
        row
    );
    let built = users.build(user_config(&config)).await.unwrap();
    let snapshot = built.router.get().unwrap().catalog_snapshot();
    assert_eq!(snapshot.models.len(), 1_usize);
    assert_eq!(
        snapshot.models.first().and_then(DeploymentSpec::id),
        Some("user-one")
    );
    let completion = &built.calls.completion;
    completion
        .acompletion(chat_request("user-model"), None, None)
        .await
        .unwrap();
    assert!(sent_head(upstream).contains("authorization: bearer user-key"));
}

#[tokio::test]
async fn ignore_invalid_deployments_accepts_only_invalid_rows() {
    let config =
        format!(r#"{{"model_list":[{UNSUPPORTED_ROW}],"ignore_invalid_deployments":true}}"#);
    let built = source().build(user_config(&config)).await.unwrap();
    assert_eq!(model_names(&built), vec!["unsupported-model".to_owned()]);
    let snapshot = built.router.get().unwrap().catalog_snapshot();
    assert!(snapshot.models.is_empty());
}

#[tokio::test]
async fn every_invalid_row_is_skipped_before_the_executor() {
    let row = r#"{"model_name":"user-mystery","model_info":{"id":"user-mystery"},"litellm_params":{"model":"mystery-model","api_base":"http://127.0.0.1:1/v1","api_key":"user-key"}}"#;
    let config = format!(r#"{{"model_list":[{row}],"ignore_invalid_deployments":true}}"#);
    let built = source().build(user_config(&config)).await.unwrap();
    assert_eq!(model_names(&built), vec!["user-mystery".to_owned()]);
    let snapshot = built.router.get().unwrap().catalog_snapshot();
    assert!(snapshot.models.is_empty());
}

#[tokio::test]
async fn an_ignored_model_name_blocks_its_deployment_id_collision() {
    let upstream = answering();
    let address = upstream.address.to_string();
    let users = source_at(UNREACHABLE);
    let config = format!(
        r#"{{"model_list":[{},{}],"ignore_invalid_deployments":true}}"#,
        user_row(&address, "unsupported-model"),
        UNSUPPORTED_ROW
    );
    let built = users.build(user_config(&config)).await.unwrap();
    assert_eq!(
        model_names(&built),
        vec!["unsupported-model".to_owned(), "user-model".to_owned(),]
    );
    let snapshot = built.router.get().unwrap().catalog_snapshot();
    assert_eq!(snapshot.models.len(), 1_usize);
    assert_eq!(
        snapshot.models.first().and_then(DeploymentSpec::id),
        Some("unsupported-model")
    );
    let completion = &built.calls.completion;
    let refused = completion
        .acompletion(chat_request("unsupported-model"), None, None)
        .await;
    let Err(_refused) = refused else {
        panic!("the ignored model name routed by its colliding deployment id");
    };
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn a_user_row_keeps_its_deployment_limit_defaults() {
    let row = format!(
        r#"{{"model_name":"user-model","model_info":{{"id":"user-one"}},"litellm_params":{{"model":"openai/gpt-4o","api_base":"http://{UNREACHABLE}/v1","api_key":"user-key","default_api_key_rpm_limit":50,"default_api_key_tpm_limit":1000}}}}"#
    );
    let config = format!(r#"{{"model_list":[{row}]}}"#);
    let built = source().build(user_config(&config)).await.unwrap();
    let snapshot = built.router.get().unwrap().catalog_snapshot();
    let params = &snapshot.models.first().unwrap().litellm_params;
    assert!(matches!(
        params.get("default_api_key_rpm_limit"),
        Some(Json::Number(value)) if value.as_u64() == Some(50_u64)
    ));
    assert!(matches!(
        params.get("default_api_key_tpm_limit"),
        Some(Json::Number(value)) if value.as_u64() == Some(1000_u64)
    ));
}

// the proxy's legacy settings are keyed by model id, so a user custom row with config.yaml's id keeps its own base
#[tokio::test]
async fn refuse_a_config_yaml_global_base_to_reach_a_custom_row() {
    let headers = [("content-type", "application/json")];
    let upstream = serve(reply("200 OK", &headers, CUSTOM_ANSWER), Duration::ZERO).unwrap();
    let users = legacy_source(LEGACY_PROXY_CONFIG).await;
    assert_eq!(
        users
            .state
            .shared
            .legacy_providers
            .settings
            .api_base
            .as_deref(),
        Some("http://127.0.0.1:1/proxy-global")
    );
    assert!(
        users
            .state
            .shared
            .legacy_providers
            .configured
            .get("proxy-one")
            .is_some_and(|flags| flags.base)
    );
    let row = format!(
        r#"{{"model_name":"user-model","model_info":{{"id":"proxy-one"}},"litellm_params":{{"model":"custom/user-model","custom_llm_provider":"custom","api_base":"http://{}/generate"}}}}"#,
        upstream.address
    );
    let config = format!(r#"{{"model_list":[{row}]}}"#);
    let built = users.build(user_config(&config)).await.unwrap();
    Box::pin(call_leg(&built, CallLeg::Completion))
        .await
        .unwrap();
    let taken = upstream.finish().unwrap();
    assert_eq!(taken.line, "POST /generate HTTP/1.1");
}

// the generate content adapter keeps a found deployment's key when the call has none, so a keyless row must find only its own
#[tokio::test]
async fn refuse_a_keyless_row_the_proxy_key_on_generate_content() {
    let upstream = answering();
    let address = upstream.address.to_string();
    let users = source_at(&address);
    let row = format!(
        r#"{{"model_name":"user-model","model_info":{{"id":"proxy-one"}},"litellm_params":{{"model":"openai/gpt-4o","api_base":"http://{address}/v1"}}}}"#
    );
    let config = format!(r#"{{"model_list":[{row}]}}"#);
    let built = users.build(user_config(&config)).await.unwrap();
    assert!(!Arc::ptr_eq(
        &built.calls.genai.executor,
        &users.state.executor
    ));
    let Err(_refused) = Box::pin(call_leg(&built, CallLeg::GenerateContent)).await else {
        panic!("the keyless row answered");
    };
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn refuse_cache_responses_without_a_proxy_cache_installs_none() {
    let users = source();
    let config = format!(
        r#"{{"model_list":[{}],"cache_responses":true}}"#,
        user_row(UNREACHABLE, "user-one")
    );
    let built = users.build(user_config(&config)).await.unwrap();
    let router = built.router.get().unwrap();
    assert!(!router.cache_responses.load(Ordering::SeqCst));
    assert!(users.state.shared.response_cache.get().is_none());
}
