use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{serve, serve_each};
use betterlite_models::decisions::Json;
use betterlite_provider::bedrock_dispatch::runtime::identity;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::deployment_identity::stable_id::{generate_model_id, generated_ids};
use betterlite_router::router_observations::logged::model_info_id;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_sdk::router_completion::types::{AsyncAnswer, Deployment};
use rstest::rstest;
use tower::ServiceExt as _;

use super::{
    ANSWER, ChatTarget, Leg, answering, assert_bearer, attempt, installed, target, upsert,
};
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::chat_stream::tests::booted;
use crate::app::inference::completion_target::targets::DeploymentPick;
use crate::app::inference::router_completion::identity::catalog::installed_rows;
use crate::app::inference::router_completion::identity::startup_ids;
use crate::app::inference::router_completion::router_completion;
use crate::app::inference::router_completion::tests::startup::{load_before_exports, loaded_state};
use crate::app::inference::router_completion::tests::{chat_request, install_router, state_from};
use crate::app::inference::tests::booted_proxy;

#[rstest]
#[case::explicit("model_info: {id: staging}, ", "model_info: {id: production}, ")]
#[case::implicit("", "")]
#[tokio::test]
async fn filtered_catalog_uses_the_active_rows_client(#[case] first: &str, #[case] second: &str) {
    let staging = answering();
    let production = answering();
    let yaml = format!(
        "model_list:\n  - {{model_name: chat, {first}litellm_params: {{model: openai/gpt-4o, api_key: staging-key, api_base: 'http://{}/v1', ssl_verify: true}}}}\n  - {{model_name: chat, {second}litellm_params: {{model: openai/gpt-4o, api_key: production-key, api_base: 'http://{}/v1', ssl_verify: false}}}}\nrouter_settings:\n  num_retries: 0\n",
        staging.address, production.address
    );
    let state = state_from(&yaml, &BTreeMap::new());
    let construction = RouterConstruction {
        environment: Some("production".to_owned()),
        ptu_cost_attribution: false,
        variables: BTreeMap::new(),
    };
    let mut parts = RouterParts::from_config(&state.config, false, construction);
    parts.entries[0].model_info.insert(
        "supported_environments".to_owned(),
        Json::List(vec![Json::Text("staging".to_owned())]),
    );
    let router = ProxyRouter::build(parts).unwrap();
    assert_eq!(router.catalog_snapshot().models.len(), 1);
    assert!(state.shared.router.install(router));
    let completion = router_completion(&state).unwrap().completion;
    completion
        .acompletion(chat_request(), None, None)
        .await
        .unwrap();
    assert_bearer(production, "production-key");
    assert!(matches!(staging.finish(), Err(FixtureError::NoRequest)));
}

#[test]
fn identity_keeps_loaded_references_and_literal_strings_in_yaml_order() {
    let yaml = "environment_variables: {MODEL: changed, BASE: changed, VERSION: changed}
model_list:
  - model_name: chat
    litellm_params: {api_base: os.environ/BASE, api_key: 'true', model: os.environ/MODEL, api_version: os.environ/VERSION, ssl_verify: true}";
    let config = ConfigLoader {
        lookup: BTreeMap::from([
            ("MODEL".to_owned(), "openai/gpt-4o".to_owned()),
            ("BASE".to_owned(), "https://original.test/v1".to_owned()),
            ("VERSION".to_owned(), "v1".to_owned()),
        ]),
    }
    .load(yaml)
    .unwrap();
    let expected = serde_json::from_str(
        r#"{"api_base":"https://original.test/v1","api_key":"true","model":"openai/gpt-4o","api_version":"v1","ssl_verify":true}"#
    ).unwrap();
    let id = generate_model_id("chat", &expected);
    assert_eq!(generated_ids(&config)[0], Some(id));
}

#[test]
fn identity_keeps_distinct_text_from_independent_deployment_sections() {
    let yaml = "environment_variables: {PROVIDER: changed, PROTOCOL: changed, PING: changed, MOCK: changed}
model_list:
  - model_name: chat
    litellm_params:
      model: gpt-4o
      custom_llm_provider: os.environ/PROVIDER
      realtime_protocol: os.environ/PROTOCOL
      keepalive_seconds: os.environ/PING
      mock_response: os.environ/MOCK";
    let config = ConfigLoader {
        lookup: BTreeMap::from([
            ("PROVIDER".to_owned(), "openai".to_owned()),
            ("PROTOCOL".to_owned(), "websocket".to_owned()),
            ("PING".to_owned(), "12".to_owned()),
            ("MOCK".to_owned(), "mock reply".to_owned()),
        ]),
    }
    .load(yaml)
    .unwrap();
    let expected = serde_json::from_str(
        r#"{"model":"gpt-4o","custom_llm_provider":"openai","realtime_protocol":"websocket","keepalive_seconds":"12","mock_response":"mock reply"}"#,
    )
    .unwrap();
    assert_eq!(
        generated_ids(&config)[0],
        Some(generate_model_id("chat", &expected))
    );
}

#[test]
fn identity_keeps_the_loaded_aws_and_numeric_parameters_before_exports() {
    let yaml = "environment_variables: {SETTING: replaced, VALUE: '9'}
model_list:
  - model_name: aws
    litellm_params:
      model: bedrock/m
      custom_llm_provider: os.environ/SETTING
      aws_region_name: os.environ/SETTING
      aws_access_key_id: os.environ/SETTING
      aws_secret_access_key: os.environ/SETTING
      aws_session_token: os.environ/SETTING
      aws_session_name: os.environ/SETTING
      aws_profile_name: os.environ/SETTING
      aws_role_name: os.environ/SETTING
      aws_web_identity_token: os.environ/SETTING
      aws_sts_endpoint: os.environ/SETTING
      aws_external_id: os.environ/SETTING
      timeout: os.environ/VALUE
      stream_timeout: os.environ/VALUE
      max_retries: os.environ/VALUE
      rpm: os.environ/VALUE
      tpm: os.environ/VALUE
      weight: os.environ/VALUE";
    let lookup = BTreeMap::from([
        ("SETTING".to_owned(), "bedrock".to_owned()),
        ("VALUE".to_owned(), "7".to_owned()),
    ]);
    let config = ConfigLoader { lookup }.load(yaml).unwrap();
    let expected = serde_json::from_str(
        r#"{"model":"bedrock/m","custom_llm_provider":"bedrock","aws_region_name":"bedrock","aws_access_key_id":"bedrock","aws_secret_access_key":"bedrock","aws_session_token":"bedrock","aws_session_name":"bedrock","aws_profile_name":"bedrock","aws_role_name":"bedrock","aws_web_identity_token":"bedrock","aws_sts_endpoint":"bedrock","aws_external_id":"bedrock","timeout":"7","stream_timeout":"7","max_retries":"7","rpm":"7","tpm":"7","weight":"7"}"#
    ).unwrap();
    let original = generate_model_id("aws", &expected);
    assert_eq!(generated_ids(&config)[0], Some(original));
}

#[test]
fn identity_matches_each_loaded_value_to_its_own_parameter() {
    let yaml = "environment_variables: {REGION: changed, ACCOUNT: changed, TEMP: '9', TOKENS: '9', FLAG: 'true'}
model_list:
  - model_name: aws
    litellm_params:
      model: bedrock/m
      user: os.environ/ACCOUNT
      aws_region_name: os.environ/REGION
      service_tier: default
      store: os.environ/FLAG
      temperature: os.environ/TEMP
      max_tokens: os.environ/TOKENS";
    let config = ConfigLoader {
        lookup: BTreeMap::from([
            ("REGION".to_owned(), "us-east-1".to_owned()),
            ("ACCOUNT".to_owned(), "caller".to_owned()),
            ("TEMP".to_owned(), "0.5".to_owned()),
            ("TOKENS".to_owned(), "48".to_owned()),
            ("FLAG".to_owned(), "false".to_owned()),
        ]),
    }
    .load(yaml)
    .unwrap();
    let expected = serde_json::from_str(
        r#"{"model":"bedrock/m","user":"caller","aws_region_name":"us-east-1","service_tier":"default","store":false,"temperature":"0.5","max_tokens":"48"}"#
    ).unwrap();
    assert_eq!(
        generated_ids(&config)[0],
        Some(generate_model_id("aws", &expected))
    );
}

#[rstest]
#[case::credentials("api_key")]
#[case::user("user")]
#[case::service_tier("service_tier")]
#[case::effort("reasoning_effort")]
#[case::cache_key("prompt_cache_key")]
#[case::retention("prompt_cache_retention")]
#[case::safety("safety_identifier")]
#[case::verbosity("verbosity")]
#[case::keepalive("keepalive_seconds")]
#[case::protocol("realtime_protocol")]
fn bedrock_runtime_preserves_keys_resolved_before_yaml_exports(#[case] field: &str) {
    let yaml = format!("environment_variables: {{ROW_KEY: exported}}
model_list:
  - model_name: aws
    litellm_params: {{model: bedrock/m, aws_region_name: us-east-1, ssl_verify: false, {field}: os.environ/ROW_KEY}}
  - model_name: aws
    litellm_params: {{model: bedrock/m, aws_region_name: us-east-1, ssl_verify: false, {field}: exported}}");
    let (config, exported) = load_before_exports(&yaml);
    let expected = serde_json::from_str(&format!(
        r#"{{"model":"bedrock/m","aws_region_name":"us-east-1","ssl_verify":false,"{field}":"original"}}"#
    )).unwrap();
    assert_eq!(
        generated_ids(&config)[0],
        Some(generate_model_id("aws", &expected))
    );
    let state = loaded_state(&config, &exported);
    let bedrock = state
        .anthropic_runtime
        .runtime
        .as_ref()
        .unwrap()
        .bedrock
        .as_ref()
        .unwrap();
    let deployments = &state.executor.deployments;
    assert_eq!(
        identity(&bedrock.ids, Some(&deployments[0].model_id)),
        Some(0)
    );
    assert_eq!(
        identity(&bedrock.ids, Some(&deployments[1].model_id)),
        Some(1)
    );
}

#[test]
fn identity_keeps_loaded_request_numbers_and_flags_before_exports() {
    let yaml = "environment_variables: {VALUE: '9', FLAG: 'false'}
model_list:
  - model_name: aws
    litellm_params:
      model: bedrock/m
      max_parallel_requests: os.environ/VALUE
      mock_response: os.environ/VALUE
      temperature: os.environ/VALUE
      top_p: os.environ/VALUE
      n: os.environ/VALUE
      max_tokens: os.environ/VALUE
      max_completion_tokens: os.environ/VALUE
      presence_penalty: os.environ/VALUE
      frequency_penalty: os.environ/VALUE
      seed: os.environ/VALUE
      top_logprobs: os.environ/VALUE
      parallel_tool_calls: os.environ/FLAG
      logprobs: os.environ/FLAG
      store: os.environ/FLAG
      use_xai_oauth: os.environ/FLAG";
    let config = ConfigLoader {
        lookup: BTreeMap::from([
            ("VALUE".to_owned(), "1".to_owned()),
            ("FLAG".to_owned(), "true".to_owned()),
        ]),
    }
    .load(yaml)
    .unwrap();
    let expected = serde_json::from_str(
        r#"{"model":"bedrock/m","max_parallel_requests":"1","mock_response":"1","temperature":"1","top_p":"1","n":"1","max_tokens":"1","max_completion_tokens":"1","presence_penalty":"1","frequency_penalty":"1","seed":"1","top_logprobs":"1","parallel_tool_calls":true,"logprobs":true,"store":true,"use_xai_oauth":true}"#
    ).unwrap();
    assert_eq!(
        generated_ids(&config)[0],
        Some(generate_model_id("aws", &expected))
    );
}

#[rstest]
#[case::input("itpm", "", "900")]
#[case::output("otpm", "", "900")]
#[case::shadowed_input("itpm", "itpm: 900", "800")]
#[case::shadowed_output("otpm", "otpm: 900", "800")]
fn bedrock_token_limits_distinguish_runtime_indices_before_exports(
    #[case] field: &str,
    #[case] top: &str,
    #[case] export: &str,
) {
    let yaml = format!(
        "environment_variables: {{LIMIT: '{export}'}}
model_list:
  - model_name: aws
    {top}
    litellm_params: {{model: bedrock/m, {field}: os.environ/LIMIT}}
  - model_name: aws
    {top}
    litellm_params: {{model: bedrock/m, {field}: 900}}"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::from([("LIMIT".to_owned(), "1200".to_owned())]),
    }
    .load(&yaml)
    .unwrap();
    let exported = BTreeMap::from([("LIMIT".to_owned(), export.to_owned())]);
    let state = loaded_state(&config, &exported);
    let runtime = state.anthropic_runtime.runtime.as_ref().unwrap();
    let ids = &runtime.bedrock.as_ref().unwrap().ids;
    let deployments = &state.executor.deployments;
    assert_eq!(identity(ids, Some(&deployments[0].model_id)), Some(0));
    assert_eq!(identity(ids, Some(&deployments[1].model_id)), Some(1));
    let original =
        serde_json::from_str(&format!(r#"{{"model":"bedrock/m","{field}":"1200"}}"#)).unwrap();
    let id = generate_model_id("aws", &original);
    assert_eq!(startup_ids(&config)[&id].index, 0);
}

fn bedrock_timeout_catalog(config: &Config) -> (Arc<DeploymentCatalog>, String, String) {
    let mut parts = RouterParts::from_config(config, false, RouterConstruction::default());
    let params = |value: &str| {
        serde_json::from_str(&format!(
            r#"{{"model":"bedrock/m","request_timeout":"{value}"}}"#
        ))
        .unwrap()
    };
    parts.entries[0].litellm_params = params("0.10");
    parts.entries[1].litellm_params = params("1e-1");
    let first = generate_model_id("aws", &parts.entries[0].litellm_params);
    let second = generate_model_id("aws", &parts.entries[1].litellm_params);
    assert_eq!(
        parts.generated_ids,
        [Some(first.clone()), Some(second.clone())]
    );
    let catalog = ProxyRouter::build(parts).unwrap().catalog_snapshot();
    (catalog, first, second)
}

#[test]
fn bedrock_timeout_spellings_keep_their_own_catalog_and_runtime_indices() {
    let yaml = "environment_variables: {FIRST: '5', SECOND: '5'}
model_list:
  - model_name: aws
    litellm_params: {model: bedrock/m, request_timeout: os.environ/FIRST}
  - model_name: aws
    litellm_params: {model: bedrock/m, request_timeout: os.environ/SECOND}";
    let config = ConfigLoader {
        lookup: BTreeMap::from([
            ("FIRST".to_owned(), "0.10".to_owned()),
            ("SECOND".to_owned(), "1e-1".to_owned()),
        ]),
    }
    .load(yaml)
    .unwrap();
    let exported = BTreeMap::from([
        ("FIRST".to_owned(), "5".to_owned()),
        ("SECOND".to_owned(), "5".to_owned()),
    ]);
    let state = loaded_state(&config, &exported);
    let (catalog, first, second) = bedrock_timeout_catalog(&config);
    let aliases = startup_ids(&config);
    let rows = installed_rows(&config, &catalog, &aliases);
    assert_eq!(rows[&first].index, 0);
    assert_eq!(rows[&second].index, 1);
    let runtime = state.anthropic_runtime.runtime.as_ref().unwrap();
    let ids = &runtime.bedrock.as_ref().unwrap().ids;
    let deployments = &state.executor.deployments;
    assert_eq!(identity(ids, Some(&deployments[0].model_id)), Some(0));
    assert_eq!(identity(ids, Some(&deployments[1].model_id)), Some(1));
}

#[rstest]
#[case::regional_second(1)]
#[case::regional_first(0)]
#[tokio::test]
async fn full_file_ids_select_the_correct_bedrock_runtime_despite_typed_alias_collisions(
    #[case] regional: usize,
) {
    let mut rows = ["{model: bedrock/m}"; 2];
    rows[regional] = "{model: bedrock/m, aws_region_name: us-east-1}";
    let yaml = format!(
        "model_list:\n  - model_name: aws\n    litellm_params: {}\n  - model_name: aws\n    litellm_params: {}",
        rows[0], rows[1]
    );
    let env = BTreeMap::new();
    let state = state_from(&yaml, &env);
    let first = generated_ids(&state.config)[0].clone().unwrap();
    let second = generated_ids(&state.config)[1].clone().unwrap();
    let mut parts = RouterParts::from_config(&state.config, false, RouterConstruction::default());
    assert_eq!(
        parts.generated_ids,
        [Some(first.clone()), Some(second.clone())]
    );
    parts.entries[regional].litellm_params.insert(
        "aws_region_name".to_owned(),
        Json::Text("us-east-1".to_owned()),
    );
    let router = ProxyRouter::build(parts).unwrap();
    let aliases = startup_ids(&state.config);
    let installed_ids = installed_rows(&state.config, &router.catalog_snapshot(), &aliases);
    assert_eq!(installed_ids[&first].index, 0);
    assert_eq!(installed_ids[&second].index, 1);
    assert!(state.shared.router.install(router));
    let picker = target(&state).picker;
    let request = |id: &str| attempt(&format!(r#","model_info":{{"id":"{id}"}}"#));
    let first_pick = picker.pick(&request(&first)).unwrap();
    let second_pick = picker.pick(&request(&second)).unwrap();
    let runtime = state.anthropic_runtime.runtime.as_ref().unwrap();
    let ids = &runtime.bedrock.as_ref().unwrap().ids;
    assert_eq!(identity(ids, Some(&first_pick.model_id)), Some(0));
    assert_eq!(identity(ids, Some(&second_pick.model_id)), Some(1));
}

#[tokio::test]
async fn cache_deployment_picker_needs_only_the_gateway_and_row_inputs() {
    let state = installed("127.0.0.1:1".parse().unwrap());
    let source = target(&state).picker;
    let rows = &source.rows;
    assert!(Arc::ptr_eq(&rows.model_cost, &state.executor.model_cost));
    assert_eq!(rows.environment, state.shared.environment);
    assert_eq!(
        rows.defaults.request_timeout,
        state.config.litellm_settings.request_timeout
    );
    let picker: Arc<dyn DeploymentPick> = Arc::new(ChatTarget {
        client: source.client,
        rows: source.rows,
        leg: Leg::Async,
    });
    assert!(Arc::ptr_eq(
        &picker.client().calls.executor,
        &state.executor
    ));
    let request = attempt(r#","model_info":{"id":"dep-two"}"#);
    assert_eq!(picker.pick(&request).unwrap().model_id, "dep-two");
}

#[test]
fn capturing_identity_does_not_accept_unknown_parameters() {
    let source = "model_list:\n  - model_name: chat\n    litellm_params: {model: openai/gpt-4o, unknown_identity_field: value}";
    let error = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .unwrap_err();
    assert!(error.to_string().contains("unknown_identity_field"));
}

#[test]
fn generated_ids_are_shared_only_within_one_loaded_configuration() {
    let source = "model_list:\n  - model_name: chat\n    litellm_params: {model: openai/gpt-4o, api_key: os.environ/KEY}";
    let load = |key: &str| {
        ConfigLoader {
            lookup: BTreeMap::from([("KEY".to_owned(), key.to_owned())]),
        }
        .load(source)
        .unwrap()
    };
    let first = load("first");
    let snapshot = first.clone();
    let ids = generated_ids(&first);
    assert!(Arc::ptr_eq(&ids, &generated_ids(&snapshot)));
    assert_ne!(ids, generated_ids(&load("second")));
}

#[test]
fn identity_retains_secret_references_without_printing_them() {
    let config = ConfigLoader {
        lookup: BTreeMap::from([("KEY".to_owned(), "sensitive-value".to_owned())]),
    }
    .load("model_list:\n  - model_name: chat\n    litellm_params: {model: openai/gpt-4o, api_key: os.environ/KEY}")
    .unwrap();
    let expected =
        serde_json::from_str(r#"{"model":"openai/gpt-4o","api_key":"sensitive-value"}"#).unwrap();
    assert_eq!(
        generated_ids(&config)[0],
        Some(generate_model_id("chat", &expected))
    );
    let debug = format!("{:?}", config.sections.deployment_identity);
    assert!(!debug.contains("sensitive-value"));
}

#[rstest]
#[case::configured_answer("mock_response: same")]
#[case::configured_timeout("mock_timeout: true")]
fn mock_setup_keeps_the_complete_router_identity(#[case] setting: &str) {
    let source = format!(
        "model_list:\n  - model_name: chat\n    litellm_params: {{model: openai/gpt-4o, ssl_verify: true, {setting}}}\n  - model_name: chat\n    litellm_params: {{model: openai/gpt-4o, ssl_verify: false, {setting}}}"
    );
    let state = state_from(&source, &BTreeMap::new());
    let chat = &state.executor;
    let [first, second] = chat.deployments.as_slice() else {
        panic!("both mock rows must load");
    };
    assert_ne!(first.model_id, second.model_id);
    assert_eq!(
        generated_ids(&state.config).as_ref(),
        [Some(first.model_id.clone()), Some(second.model_id.clone())]
    );
    assert!(chat.mock.responses.contains_key(&first.model_id));
    assert!(chat.mock.responses.contains_key(&second.model_id));
}

fn reserved_mock() -> (String, String) {
    let params = r#"{"model":"openai/gpt-4o","mock_response":"hello","rpm":10}"#;
    let id = generate_model_id("chat", &serde_json::from_str(params).unwrap());
    let source = format!(
        "model_list:
  - model_name: other
    model_info: {{id: '{id}'}}
    litellm_params: {{model: openai/gpt-4o-mini, rpm: 10}}
  - model_name: chat
    litellm_params: {params}"
    );
    (source, id)
}

#[rstest]
#[case::buffered(false)]
#[case::streaming(true)]
#[tokio::test]
async fn chat_header_uses_the_generated_id_when_another_group_declares_it(#[case] stream: bool) {
    let (source, id) = reserved_mock();
    let (app, state) = Box::pin(booted(&source)).await;
    assert_eq!(generated_ids(&state.config)[1].as_ref(), Some(&id));
    assert_eq!(state.executor.deployments[1].model_id, id);
    let request = Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .body(Body::from(format!(
            r#"{{"model":"chat","messages":[],"stream":{stream}}}"#
        )))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-litellm-model-id"], id.as_str());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dynamic_rate_limiter_finds_the_mock_by_its_generated_id() {
    let (source, id) = reserved_mock();
    let config = format!(
        "{source}\nlitellm_settings: {{callbacks: [dynamic_rate_limiter]}}\ngeneral_settings: {{master_key: sk-test-master}}"
    );
    let provider = booted_proxy::answering(booted_proxy::ANSWER);
    let proxy = Box::pin(booted_proxy::boot(
        &config,
        &[],
        booted_proxy::key("{}"),
        provider,
    ))
    .await;
    assert!(install_router(&proxy.state, false));
    let answer = booted_proxy::chat(&proxy, r#"{"model":"chat","messages":[]}"#).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(answer.headers["x-litellm-model-id"], id.as_str());
    assert_eq!(answer.headers["x-litellm-model_group"], "chat");
    assert_eq!(answer.headers["x-ratelimit-remaining-model-requests"], "9");
    assert_eq!(
        answer.headers["x-ratelimit-remaining-litellm-project-requests"],
        "9"
    );
    assert_eq!(booted_proxy::provider_calls(&proxy), 0);
    booted_proxy::stop(&proxy).await;
}

pub(super) fn assert_provider_reply(answer: AsyncAnswer, id: &str) {
    let AsyncAnswer::Response(body) = answer else {
        panic!("expected a buffered reply");
    };
    let Json::Object(fields) = *body else {
        panic!("expected a chat completion");
    };
    assert_eq!(fields["id"], Json::Text("answer".to_owned()));
    let Json::Object(hidden) = &fields["_hidden_params"] else {
        panic!("missing router metadata");
    };
    assert_eq!(hidden["model_id"], Json::Text(id.to_owned()));
}

fn timed_attempt(router: &RouterCompletion, row: &DeploymentSpec, seconds: &str) -> RequestMap {
    let deployment = Deployment {
        model_name: row.model_name.clone(),
        model_info: row.model_info.clone(),
        litellm_params: row.litellm_params.clone(),
    };
    let mut request = chat_request();
    router
        .parts
        .clients
        .update(&deployment, &mut request)
        .unwrap();
    assert_eq!(
        request["timeout"],
        serde_json::from_str::<Json>(seconds).unwrap()
    );
    request
}

#[tokio::test]
async fn real_row_beats_mock() {
    let response = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(response, Duration::from_millis(500)).unwrap();
    let base = format!("http://{}/v1", upstream.address);
    let real = format!(
        r#"{{"model":"openai/gpt-4o","api_base":"{base}","api_key":"real-key","weight":1,"request_timeout":5,"ssl_verify":false}}"#
    );
    let id = generate_model_id("chat", &serde_json::from_str(&real).unwrap());
    let source = format!(
        "model_list:
  - model_name: chat
    litellm_params: {real}
  - model_name: chat
    model_info: {{id: '{id}'}}
    litellm_params: {{model: openai/gpt-4o, api_base: '{base}', api_key: mock-key, weight: 0, request_timeout: 0.1, ssl_verify: true, mock_response: intercepted}}
router_settings: {{num_retries: 0}}"
    );
    let state = state_from(&source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    assert_eq!(catalog.models.len(), 2);
    assert_eq!(catalog.name_index["chat"], [0, 1]);
    assert_eq!(catalog.id_index[&id], 1);
    assert_eq!(catalog.models[0].id(), Some(id.as_str()));
    assert_eq!(catalog.models[1].id(), Some(id.as_str()));
    let router = router_completion(&state).unwrap().completion;
    let handle = logging(0.0);
    let answer = router
        .acompletion(chat_request(), Some(&handle), None)
        .await
        .unwrap();
    assert_provider_reply(answer, &id);
    assert_bearer(upstream, "real-key");
    assert_eq!(
        model_info_id(&handle.state.lock().unwrap().litellm_params),
        Some(id.as_str())
    );
    timed_attempt(&router, &catalog.models[0], "5.0");
    timed_attempt(&router, &catalog.models[1], "0.1");
}

#[tokio::test]
async fn declared_twins_keep_timeouts() {
    let source = "model_list:
  - model_name: chat
    model_info: {id: shared}
    litellm_params: {model: openai/gpt-4o, request_timeout: 2}
  - model_name: chat
    model_info: {id: shared}
    litellm_params: {model: openai/gpt-4o, request_timeout: 7}";
    let state = state_from(source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    let [first, second] = catalog.models.as_slice() else {
        panic!("both declarations belong in the catalog");
    };
    timed_attempt(&router, first, "2.0");
    timed_attempt(&router, second, "7.0");
}

#[tokio::test]
async fn shared_id_keeps_the_selected_endpoint_and_key_override() {
    let first = answering();
    let second = answering();
    let source = format!(
        "model_list:
  - model_name: chat
    model_info: {{id: shared}}
    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{}/v1', api_key: unused, weight: 0}}
  - model_name: chat
    model_info: {{id: shared}}
    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{}/v1', api_key: selected, weight: 1}}
router_settings: {{num_retries: 0}}",
        first.address, second.address
    );
    let state = state_from(&source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let mut request = chat_request();
    request.insert("api_key".to_owned(), Json::Text("caller-key".to_owned()));
    let answer = router.acompletion(request, None, None).await.unwrap();
    assert_provider_reply(answer, "shared");
    assert_bearer(second, "caller-key");
    assert!(matches!(first.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn wildcard_keeps_upstream() {
    let wildcard = answering();
    let other = answering();
    let params = format!(
        r#"{{"model":"openai/*","api_base":"http://{}/v1","api_key":"pattern-key"}}"#,
        wildcard.address
    );
    let id = generate_model_id("alias/*", &serde_json::from_str(&params).unwrap());
    let source = format!(
        "model_list:
  - model_name: other
    model_info: {{id: '{id}'}}
    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{}/v1', api_key: other-key}}
  - model_name: alias/*
    litellm_params: {params}
router_settings: {{num_retries: 0}}",
        other.address
    );
    let state = state_from(&source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let mut request = chat_request();
    request.insert("model".to_owned(), Json::Text("alias/gpt-4o".to_owned()));
    let answer = router.acompletion(request, None, None).await.unwrap();
    assert_provider_reply(answer, &id);
    let sent = wildcard.finish().unwrap();
    let body: RequestMap = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(body["model"], Json::Text("gpt-4o".to_owned()));
    assert!(
        sent.head
            .to_lowercase()
            .contains("authorization: bearer pattern-key")
    );
    assert!(matches!(other.finish(), Err(FixtureError::NoRequest)));
    assert_eq!(state.executor.deployments[1].litellm_model, "openai/*");
}

#[tokio::test]
async fn live_row_owns_its_id() {
    let startup = answering();
    let live = answering();
    let source = format!(
        "model_list:
  - model_name: chat
    model_info: {{id: shared, db_model: true}}
    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{}/v1', api_key: startup-key, mock_response: intercepted}}
router_settings: {{num_retries: 0}}",
        startup.address
    );
    let state = state_from(&source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let params = format!(
        r#"{{"model":"openai/gpt-4o","api_base":"http://{}/v1","api_key":"live-key"}}"#,
        live.address
    );
    upsert(
        &state.shared.router,
        DeploymentSpec {
            model_name: "live".to_owned(),
            model_info: serde_json::from_str(r#"{"id":"shared","db_model":true}"#).unwrap(),
            litellm_params: serde_json::from_str(&params).unwrap(),
            extra: RequestMap::new(),
        },
    );
    let mut request = chat_request();
    request.insert("model".to_owned(), Json::Text("live".to_owned()));
    let answer = router.acompletion(request, None, None).await.unwrap();
    assert_provider_reply(answer, "shared");
    assert_bearer(live, "live-key");
    assert!(matches!(startup.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn startup_db_model_keeps_id() {
    let upstream = answering();
    let yaml = format!(
        "model_list:
  - model_name: chat
    model_info: {{id: configured, db_model: true}}
    litellm_params: {{model: bedrock/chat_completions/test, api_key: trusted, api_base: 'http://{}', aws_region_name: us-east-1}}
router_settings: {{num_retries: 0}}",
        upstream.address
    );
    let state = state_from(&yaml, &BTreeMap::new());
    let mut parts = RouterParts::from_config(&state.config, false, RouterConstruction::default());
    // The typed model list omits the db_model flag that file startup passes to the router.
    parts.entries[0]
        .model_info
        .insert("db_model".to_owned(), Json::Bool(true));
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
    let router = router_completion(&state).unwrap().completion;
    let answer = router
        .acompletion(chat_request(), None, None)
        .await
        .unwrap();
    assert_provider_reply(answer, "configured");
    assert_eq!(
        upstream.finish().unwrap().line,
        "POST /openai/v1/chat/completions HTTP/1.1"
    );
}

#[rstest]
#[case::database(true)]
#[case::read_through(false)]
#[tokio::test]
async fn live_upsert_uses_its_own_id_for_dispatch_and_logging(#[case] database: bool) {
    let upstream = answering();
    let source = "model_list:\n  - model_name: chat\n    litellm_params: {model: openai/gpt-4o, mock_response: hello}";
    let state = state_from(source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let key = "live-id";
    let mut model_info = RequestMap::from([("id".to_owned(), Json::Text(key.to_owned()))]);
    if database {
        model_info.insert("db_model".to_owned(), Json::Bool(true));
    }
    let params = format!(
        r#"{{"model":"openai/gpt-4o","api_base":"http://{}/v1","api_key":"live-key"}}"#,
        upstream.address
    );
    upsert(
        &state.shared.router,
        DeploymentSpec {
            model_name: "live".to_owned(),
            model_info,
            litellm_params: serde_json::from_str(&params).unwrap(),
            extra: RequestMap::new(),
        },
    );
    let mut request = chat_request();
    request.insert("model".to_owned(), Json::Text("live".to_owned()));
    let handle = logging(0.0);
    router
        .acompletion(request, Some(&handle), None)
        .await
        .unwrap();
    assert_bearer(upstream, "live-key");
    let logged = handle.state.lock().unwrap();
    assert_eq!(model_info_id(&logged.litellm_params), Some(key));
}

#[tokio::test]
async fn selecting_the_implicit_mock_keeps_the_declared_upstream_idle() {
    let upstream = answering();
    let params = r#"{"model":"openai/gpt-4o","ssl_verify":false,"mock_response":"implicit-only"}"#;
    let source = format!(
        "model_list:
  - model_name: real
    model_info: {{id: real}}
    litellm_params: {{model: openai/gpt-4o, api_key: real-key, api_base: 'http://{}/v1'}}
  - model_name: chat
    litellm_params: {params}
router_settings: {{num_retries: 0}}",
        upstream.address
    );
    let state = state_from(&source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let answer = router
        .acompletion(chat_request(), None, None)
        .await
        .unwrap();
    let AsyncAnswer::Response(body) = answer else {
        panic!("the selected mock must answer without streaming");
    };
    assert!(
        serde_json::to_string(&body)
            .unwrap()
            .contains("implicit-only")
    );
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::implicit(0, "0.1")]
#[case::declared(1, "5.0")]
#[tokio::test]
async fn each_router_id_keeps_its_endpoint_and_deadline(
    #[case] index: usize,
    #[case] seconds: &str,
) {
    let yaml = "model_list:
  - model_name: chat
    litellm_params: {model: openai/gpt-4o, api_base: https://first.example/v1, ssl_verify: false, request_timeout: 0.1}
  - model_name: chat
    model_info: {id: second}
    litellm_params: {model: openai/gpt-4o, api_base: https://second.example/v1, request_timeout: 5}";
    let state = state_from(yaml, &BTreeMap::new());
    assert!(install_router(&state, false));
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    let row = &catalog.models[index];
    let startup = &state.executor.deployments[index];
    assert_eq!(row.id(), Some(startup.model_id.as_str()));
    let router = router_completion(&state).unwrap().completion;
    let request = timed_attempt(&router, row, seconds);
    let picked = target(&state).picker.pick(&request).unwrap();
    assert_eq!(picked.endpoint, startup.endpoint);
    let clients = &state.executor.client.deployments;
    assert!(clients.contains_key(&picked.model_id));
}

#[tokio::test]
async fn selected_mock_has_its_own_reply_and_tls_client() {
    let source = "model_list:
  - model_name: chat
    model_info: {id: shared}
    litellm_params: {model: openai/gpt-4o, timeout: 30, ssl_verify: false, mock_response: picked, weight: 1}
  - model_name: chat
    model_info: {id: shared}
    litellm_params: {model: openai/gpt-4o, ssl_verify: true, mock_response: skipped, weight: 0}
  - model_name: third
    model_info: {id: control}
    litellm_params: {model: openai/gpt-4o, ssl_verify: false}";
    let state = state_from(source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let answer = router
        .acompletion(chat_request(), None, None)
        .await
        .unwrap();
    let AsyncAnswer::Response(body) = answer else {
        panic!("expected the selected mock reply");
    };
    assert!(serde_json::to_string(&body).unwrap().contains("picked"));
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    let first = &catalog.models[0];
    let mut request = first.litellm_params.clone();
    request.extend(timed_attempt(&router, first, "30.0"));
    let chat = target(&state);
    let calls = chat.picker.attempt_calls("shared", &request).await.unwrap();
    let clients = &state.executor.client.deployments;
    assert!(Arc::ptr_eq(
        &calls.executor.client.deployments,
        &clients["control"].deployments
    ));
    request.insert("ssl_verify".to_owned(), Json::Bool(true));
    let verified = chat.picker.attempt_calls("shared", &request).await.unwrap();
    assert!(!Arc::ptr_eq(
        &verified.executor.client.deployments,
        &clients["control"].deployments
    ));
}

#[tokio::test]
async fn cached_clients_follow_the_selected_destination() {
    let yaml = "model_list:
  - model_name: chat
    model_info: {id: shared}
    litellm_params: {model: openai/gpt-4o, api_base: https://one.example}
  - model_name: other
    model_info: {id: shared}
    litellm_params: {model: openai/gpt-4o, api_base: https://two.example}";
    let state = state_from(yaml, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    let clients = &router.parts.clients;
    let client = |row: &DeploymentSpec| {
        let deployment = Deployment {
            model_name: row.model_name.clone(),
            model_info: row.model_info.clone(),
            litellm_params: row.litellm_params.clone(),
        };
        let request = chat_request();
        let cached = clients.async_client(&deployment, &request);
        let Json::Object(fields) = cached else {
            panic!("missing cached client")
        };
        assert_eq!(fields["model_id"], row.model_info["id"]);
        assert_eq!(fields["model_group"], Json::Text(row.model_name.clone()));
        assert_eq!(fields["api_base"], row.litellm_params["api_base"]);
        let Json::Object(blocking) = clients.sync_client(&deployment, &request) else {
            panic!("missing blocking client");
        };
        assert_eq!(blocking["api_base"], row.litellm_params["api_base"]);
    };
    client(&catalog.models[0]);
    client(&catalog.models[1]);
}

#[tokio::test]
async fn caller_key_applies_once_at_the_selected_endpoint() {
    let response = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let configured = serve_each(vec![response.clone(), response]).unwrap();
    let alternate = answering();
    let state = installed(configured.address);
    let router = router_completion(&state).unwrap().completion;
    let mut request = chat_request();
    let base = format!("http://{}/v1", alternate.address);
    request.insert("api_base".to_owned(), Json::Text(base));
    request.insert("api_key".to_owned(), Json::Text("override-key".to_owned()));
    let answer = router.acompletion(request, None, None).await.unwrap();
    assert_provider_reply(answer, "dep-one");
    router
        .acompletion(chat_request(), None, None)
        .await
        .unwrap();
    let sent = configured.finish().unwrap();
    let first = sent[0].head.to_lowercase();
    let second = sent[1].head.to_lowercase();
    assert!(first.contains("authorization: bearer override-key"));
    assert!(second.contains("authorization: bearer startup-key"));
    assert!(matches!(alternate.finish(), Err(FixtureError::NoRequest)));
}
