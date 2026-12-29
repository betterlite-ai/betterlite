use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use betterlite_bedrock::aws_settings::sources::Credentials;
use betterlite_bedrock::signing::json_post::{JsonPost, sign_aws_json_post};
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::mock_response::MockResponse;
use betterlite_error::error::ErrorClass;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_provider::bedrock_dispatch::runtime::identity;
use betterlite_provider::provider::Provider;
use betterlite_router::deployment_identity::stable_id::generate_model_id;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::Deployment;
use betterlite_server_management::python_hooks::PythonHooks;
use chrono::NaiveDateTime;
use rstest::rstest;
use secrecy::SecretString;
use serde_json::Number;

use super::identities::assert_provider_reply;
use super::{
    AsyncAnswer, DeploymentSpec, LoggedTarget, RouterCompletion, answering, assert_bearer, attempt,
    installed, target,
};
use crate::app::inference::completion_target::targets::DeploymentPick as _;
use crate::app::inference::router_completion::identity::STARTUP_INDEX;
use crate::app::inference::router_completion::identity::catalog::installed_rows;
use crate::app::inference::router_completion::identity::startup_ids;
use crate::app::inference::router_completion::router_completion;
use crate::app::inference::router_completion::tests::{chat_request, install_router, state_from};
use crate::proxy_router::handle::{chat_params, restore_chat_params};
use crate::server::chat_setup::legacy_providers::LegacyProviders;
use crate::server::shared_state::shared as shared_state;
use crate::state::ServerState;

#[tokio::test]
async fn same_group_replacement_drops_the_old_mock_client_and_timeout() {
    let upstream = answering();
    let source = format!(
        "model_list:
  - model_name: chat
    model_info: {{id: shared, db_model: true}}
    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{}/v1', api_key: old-key, ssl_verify: false, mock_response: old, timeout: 0.1}}
router_settings: {{timeout: 8, num_retries: 0}}", upstream.address
    );
    let state = state_from(&source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let handle = state.shared.router.get().unwrap();
    let mut catalog = (*handle.catalog_snapshot()).clone();
    let row = &mut catalog.models[0];
    assert_eq!(row.model_info["db_model"], Json::Bool(true));
    row.litellm_params.shift_remove("timeout");
    row.litellm_params.shift_remove("ssl_verify");
    row.litellm_params.shift_remove("mock_response");
    row.litellm_params
        .insert("api_key".to_owned(), Json::Text("new-key".to_owned()));
    let deployment = attempt_row(row);
    *handle.catalog.write().unwrap() = Arc::new(catalog);
    check_replacement(&router, &deployment, &target(&state)).await;
    let mut request = chat_request();
    request.insert(
        "api_base".to_owned(),
        Json::Text("http://127.0.0.1:1/v1".to_owned()),
    );
    router.acompletion(request, None, None).await.unwrap();
    assert_bearer(upstream, "new-key");
}

#[tokio::test]
async fn a_selected_timeout_mock_precedes_the_response() {
    let source = "model_list:
  - model_name: chat
    model_info: {id: shared}
    litellm_params: {model: openai/gpt-4o, api_key: mock-key, timeout: 0.1, mock_timeout: true, mock_response: unreachable, weight: 1}
  - model_name: chat
    model_info: {id: shared}
    litellm_params: {model: openai/gpt-4o, mock_response: sibling, weight: 0}
router_settings: {num_retries: 0, disable_cooldowns: true}";
    let state = state_from(source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let Err(error) = router.acompletion(chat_request(), None, None).await else {
        panic!("the timeout mock must run before either response");
    };
    assert_eq!(error.class.metadata().status_code, 408);
    let mut request = chat_request();
    request.insert("mock_timeout".to_owned(), Json::Bool(false));
    request.insert(
        "mock_response".to_owned(),
        Json::Text("override".to_owned()),
    );
    let answer = router.acompletion(request, None, None).await.unwrap();
    let AsyncAnswer::Response(body) = answer else {
        panic!("expected a buffered reply");
    };
    assert!(serde_json::to_string(&body).unwrap().contains("override"));
}

#[rstest]
#[case::configured(0, "picked")]
#[case::sibling(1, "other")]
#[tokio::test]
async fn matching_id_cannot_substitute_a_siblings_mock(#[case] index: usize, #[case] reply: &str) {
    let source = "model_list:
  - model_name: chat
    model_info: {id: shared}
    litellm_params: {model: openai/gpt-4o, mock_response: picked}
  - model_name: chat
    model_info: {id: shared}
    litellm_params: {model: openai/gpt-4o, mock_response: other}";
    let state = state_from(source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    let row = &catalog.models[index];
    let deployment = attempt_row(row);
    let mut request = chat_request();
    router
        .parts
        .clients
        .update(&deployment, &mut request)
        .unwrap();
    let (calls, _) = target(&state)
        .picker
        .attempt_calls(&state.executor.deployments[index], &request)
        .await
        .unwrap();
    assert_eq!(
        calls.executor.mock.responses["shared"],
        MockResponse::Text(reply.to_owned())
    );
}

#[tokio::test]
async fn startup_position_requires_the_selected_id() {
    let state = installed("127.0.0.1:1".parse().unwrap());
    let chat = target(&state);
    let mut request = attempt(r#","model_info":{"id":"dep-two"}"#);
    request.insert(STARTUP_INDEX.to_owned(), Json::Number(Number::from(1_u32)));
    let matching = chat.picker.pick(&request).unwrap();
    assert_eq!(matching.litellm_model, "openai/gpt-4o-mini");
    request.insert(STARTUP_INDEX.to_owned(), Json::Number(Number::from(0_u32)));
    let stale = chat.picker.pick(&request).unwrap();
    assert_eq!(stale.model_id, "dep-two");
    assert_eq!(stale.litellm_model, "openai/gpt-4o");
}

#[tokio::test]
async fn a_unique_row_reuses_the_startup_client_unless_tls_changes() {
    let state = installed("127.0.0.1:1".parse().unwrap());
    let chat = target(&state);
    let mut request = RequestMap::new();
    request.insert(STARTUP_INDEX.to_owned(), Json::Number(Number::from(0_u32)));
    let (shared, _) = chat
        .picker
        .attempt_calls(&state.executor.deployments[0], &request)
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&shared, &chat.picker.client.calls));
    request.insert("mock_timeout".to_owned(), Json::Bool(false));
    let (suppressed_timeout, _) = chat
        .picker
        .attempt_calls(&state.executor.deployments[0], &request)
        .await
        .unwrap();
    assert!(!Arc::ptr_eq(&suppressed_timeout, &shared));
    request.shift_remove("mock_timeout");
    request.insert("ssl_verify".to_owned(), Json::Bool(false));
    let (changed, _) = chat
        .picker
        .attempt_calls(&state.executor.deployments[0], &request)
        .await
        .unwrap();
    assert!(!Arc::ptr_eq(&changed, &shared));
    let (again, _) = chat
        .picker
        .attempt_calls(&state.executor.deployments[0], &request)
        .await
        .unwrap();
    assert!(Arc::ptr_eq(
        &again.executor.client.deployments,
        &changed.executor.client.deployments
    ));
}

fn attempt_row(row: &DeploymentSpec) -> Deployment {
    Deployment {
        model_name: row.model_name.clone(),
        model_info: row.model_info.clone(),
        litellm_params: row.litellm_params.clone(),
    }
}

async fn check_replacement(
    router: &RouterCompletion,
    deployment: &Deployment,
    chat: &LoggedTarget,
) {
    let mut request = chat_request();
    request.insert(STARTUP_INDEX.to_owned(), Json::Number(Number::from(0_u32)));
    request.insert(
        "base_url".to_owned(),
        Json::Text("https://unused.example".to_owned()),
    );
    router
        .parts
        .clients
        .update(deployment, &mut request)
        .unwrap();
    assert_eq!(request[STARTUP_INDEX], Json::Null);
    assert!(!request.contains_key("base_url"));
    assert_eq!(
        request["timeout"],
        serde_json::from_str::<Json>("8.0").unwrap()
    );
    request.extend(deployment.litellm_params.clone());
    let picked = chat.picker.pick(&request).unwrap();
    let (calls, _) = chat.picker.attempt_calls(&picked, &request).await.unwrap();
    assert!(calls.executor.mock.responses.is_empty());
    assert!(calls.executor.client.deployments.is_empty());
}

#[rstest]
#[case::group("model_name", "other")]
#[case::model("model", "openai/gpt-4o-mini")]
#[case::base("api_base", "https://two.example")]
#[case::credential("api_key", "new")]
fn preinstalled_replacement_cannot_claim_file_settings(#[case] field: &str, #[case] value: &str) {
    let source = "model_list:
  - model_name: chat
    model_info: {id: shared, db_model: true}
    litellm_params: {model: openai/gpt-4o, api_base: https://one.example, api_key: key}";
    let state = state_from(source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let mut catalog = (*state.shared.router.get().unwrap().catalog_snapshot()).clone();
    let startup = startup_ids(&state.config);
    assert_eq!(installed_rows(&state.config, &catalog, &startup).len(), 1);
    let mut renamed = state.config.clone();
    renamed.model_list[0].model_name = "renamed".to_owned();
    assert!(installed_rows(&renamed, &catalog, &startup).is_empty());
    let row = &mut catalog.models[0];
    if field == "model_name" {
        row.model_name = value.to_owned();
    } else {
        row.litellm_params
            .insert(field.to_owned(), Json::Text(value.to_owned()));
    }
    assert!(installed_rows(&state.config, &catalog, &startup).is_empty());
}

#[tokio::test]
async fn network_mock_never_inherits_a_siblings_response_or_opens_a_transport() {
    let state = state_from(
        "litellm_settings: {network_mock: true}
model_list:
  - model_name: chat
    model_info: {id: shared}
    litellm_params: {model: openai/gpt-4o}
  - model_name: chat
    model_info: {id: shared}
    litellm_params: {model: openai/gpt-4o, mock_response: hidden}",
        &BTreeMap::new(),
    );
    let chat = target(&state);
    let mut request = RequestMap::new();
    request.insert(STARTUP_INDEX.to_owned(), Json::Number(Number::from(0_u32)));
    let (selected, _) = chat
        .picker
        .attempt_calls(&state.executor.deployments[0], &request)
        .await
        .unwrap();
    assert!(selected.executor.mock.responses.is_empty());
    assert!(selected.executor.client.network_mock);
    request.insert("ssl_verify".to_owned(), Json::Bool(false));
    let (changed, _) = chat
        .picker
        .attempt_calls(&state.executor.deployments[0], &request)
        .await
        .unwrap();
    assert!(changed.executor.client.network_mock);
    assert_eq!(chat.picker.rows.pool.client_count(), 0);
}

#[tokio::test]
async fn wildcard_expansion_keeps_the_startup_client() {
    let source = "model_list:
  - model_name: alias/*
    model_info: {id: pattern}
    litellm_params: {model: openai/*, ssl_verify: false, api_base: https://star.example}";
    let state = state_from(source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    let mut expanded = attempt_row(&catalog.models[0]);
    expanded
        .litellm_params
        .insert("model".to_owned(), Json::Text("openai/gpt-4o".to_owned()));
    let mut request = chat_request();
    request.insert("model".to_owned(), Json::Text("alias/gpt-4o".to_owned()));
    router
        .parts
        .clients
        .update(&expanded, &mut request)
        .unwrap();
    assert_eq!(request[STARTUP_INDEX], Json::Number(Number::from(0_u32)));
    let chat = target(&state);
    let (calls, _) = chat
        .picker
        .attempt_calls(&state.executor.deployments[0], &request)
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&calls, &chat.picker.client.calls));
}

#[tokio::test]
async fn filtered_mock_cannot_supply_the_active_rows_settings() {
    let upstream = answering();
    let source = format!(
        "model_list:
  - model_name: chat
    model_info: {{id: shared}}
    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{0}/v1', api_key: same, mock_response: inactive, request_timeout: 0.1, ssl_verify: false}}
  - model_name: chat
    model_info: {{id: shared}}
    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{0}/v1', api_key: same, request_timeout: 5, ssl_verify: true}}",
        upstream.address
    );
    let state = state_from(&source, &BTreeMap::new());
    let construction = RouterConstruction {
        environment: Some("production".to_owned()),
        ptu_cost_attribution: false,
        variables: BTreeMap::new(),
    };
    let mut parts = RouterParts::from_config(&state.config, false, construction);
    restore_chat_params(&mut parts, &state.config);
    parts.entries[0].model_info.insert(
        "supported_environments".to_owned(),
        Json::List(vec![Json::Text("staging".to_owned())]),
    );
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    let [active] = catalog.models.as_slice() else {
        panic!("only the active row may remain")
    };
    let router = router_completion(&state).unwrap().completion;
    let mut request = chat_request();
    router
        .parts
        .clients
        .update(&attempt_row(active), &mut request)
        .unwrap();
    assert_eq!(request[STARTUP_INDEX], Json::Number(Number::from(1_u32)));
    assert_eq!(
        request["timeout"],
        serde_json::from_str::<Json>("5.0").unwrap()
    );
    router
        .acompletion(chat_request(), None, None)
        .await
        .unwrap();
    assert_bearer(upstream, "same");
}

#[tokio::test]
async fn replacing_a_mock_before_assembly_uses_the_live_upstream() {
    let upstream = answering();
    let source = format!(
        "model_list:
  - model_name: chat
    model_info: {{id: shared, db_model: true}}
    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{}/v1', api_key: same, mock_response: old}}
router_settings: {{num_retries: 0}}", upstream.address
    );
    let state = state_from(&source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let handle = state.shared.router.get().unwrap();
    let mut catalog = (*handle.catalog_snapshot()).clone();
    catalog.models[0]
        .litellm_params
        .shift_remove("mock_response");
    *handle.catalog.write().unwrap() = Arc::new(catalog);
    let router = router_completion(&state).unwrap().completion;
    router
        .acompletion(chat_request(), None, None)
        .await
        .unwrap();
    assert_bearer(upstream, "same");
}

#[tokio::test]
async fn model_only_database_replacement_drops_all_file_settings() {
    let startup = answering();
    let live = answering();
    let source = format!(
        "model_list:
  - model_name: chat
    model_info: {{id: shared, db_model: true}}
    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{}/v1', api_key: file-key, mock_response: old, timeout: 0.1}}
router_settings: {{num_retries: 0, timeout: 8}}", startup.address
    );
    let environment = BTreeMap::from([
        ("OPENAI_API_KEY".to_owned(), "live-key".to_owned()),
        (
            "OPENAI_BASE_URL".to_owned(),
            format!("http://{}/v1", live.address),
        ),
    ]);
    let state = state_from(&source, &environment);
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let handle = state.shared.router.get().unwrap();
    let mut catalog = (*handle.catalog_snapshot()).clone();
    let row = &mut catalog.models[0];
    row.litellm_params.retain(|name, _| name == "model");
    let deployment = attempt_row(row);
    *handle.catalog.write().unwrap() = Arc::new(catalog);
    check_replacement(&router, &deployment, &target(&state)).await;
    router
        .acompletion(chat_request(), None, None)
        .await
        .unwrap();
    assert_bearer(live, "live-key");
    assert!(matches!(startup.finish(), Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::different_prefix("openai/*")]
#[case::overlap("*")]
#[tokio::test]
async fn wildcard_provider_prefix_identifies_the_selected_row(#[case] first: &str) {
    let source = format!(
        "model_list:
  - model_name: alias/*
    model_info: {{id: shared}}
    litellm_params: {{model: '{first}'}}
  - model_name: alias/*
    model_info: {{id: shared}}
    litellm_params: {{model: anthropic/*}}"
    );
    let state = state_from(&source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    let mut expanded = attempt_row(&catalog.models[1]);
    let model = Json::Text("anthropic/claude-3-opus-20240229".to_owned());
    expanded
        .litellm_params
        .insert("model".to_owned(), model.clone());
    let mut request = chat_request();
    request.insert(
        "model".to_owned(),
        Json::Text("alias/claude-3-opus-20240229".to_owned()),
    );
    router
        .parts
        .clients
        .update(&expanded, &mut request)
        .unwrap();
    assert_eq!(request[STARTUP_INDEX], Json::Number(Number::from(1_u32)));
    request.insert("model".to_owned(), model);
    let picked = target(&state).picker.pick(&request).unwrap();
    assert_eq!(Provider::slug(&picked), "anthropic");
    assert_eq!(picked.endpoint, state.executor.deployments[1].endpoint);
}

#[rstest]
#[case::openai("openai/gpt-4o")]
#[case::aleph_alpha("aleph_alpha/luminous-base-control")]
#[tokio::test]
async fn streaming_mock_timeout_returns_408_without_a_provider_call(#[case] model: &str) {
    let upstream = answering();
    let source = format!(
        "model_list:
  - model_name: chat
    model_info: {{id: shared}}
    litellm_params: {{model: {model}, api_base: 'http://{}/v1', api_key: same, mock_timeout: true, mock_response: unreachable, timeout: 0.1}}
  - model_name: other
    model_info: {{id: shared}}
    litellm_params: {{model: openai/gpt-4o}}
router_settings: {{num_retries: 0}}", upstream.address
    );
    let state = state_from(&source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let mut request = chat_request();
    request.insert("stream".to_owned(), Json::Bool(true));
    let Err(error) = router.acompletion(request, None, None).await else {
        panic!("a streaming timeout must not render a mock reply");
    };
    assert_eq!(error.class.metadata().status_code, 408);
    assert!(matches!(error.class, ErrorClass::Timeout(_)));
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn selected_mock_reports_configured_token_counts() {
    let environment = BTreeMap::from([
        (
            "DEFAULT_MOCK_RESPONSE_PROMPT_TOKEN_COUNT".to_owned(),
            "13".to_owned(),
        ),
        (
            "DEFAULT_MOCK_RESPONSE_COMPLETION_TOKEN_COUNT".to_owned(),
            "37".to_owned(),
        ),
    ]);
    let source = "model_list:
  - model_name: chat
    model_info: {id: shared}
    litellm_params: {model: openai/gpt-4o, mock_response: selected}
  - model_name: other
    model_info: {id: shared}
    litellm_params: {model: openai/gpt-4o}";
    let state = state_from(source, &environment);
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let AsyncAnswer::Response(body) = router
        .acompletion(chat_request(), None, None)
        .await
        .unwrap()
    else {
        panic!("expected a buffered mock");
    };
    let Json::Object(fields) = *body else {
        panic!("missing completion")
    };
    let Json::Object(usage) = &fields["usage"] else {
        panic!("missing token counts")
    };
    assert_eq!(usage["prompt_tokens"], Json::Number(Number::from(13_u32)));
    assert_eq!(
        usage["completion_tokens"],
        Json::Number(Number::from(37_u32))
    );
    assert_eq!(usage["total_tokens"], Json::Number(Number::from(50_u32)));
}

#[tokio::test]
async fn bedrock_uses_its_runtime_when_another_group_shares_the_id() {
    let upstream = answering();
    let source = format!(
        "model_list:
  - model_name: other
    model_info: {{id: shared}}
    litellm_params: {{model: openai/gpt-4o, mock_response: unrelated}}
  - model_name: chat
    model_info: {{id: shared}}
    litellm_params: {{model: bedrock/chat_completions/test, api_key: trusted, api_base: 'http://{}', aws_region_name: us-east-1}}
router_settings: {{num_retries: 0}}", upstream.address
    );
    let state = state_from(&source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let answer = router
        .acompletion(chat_request(), None, None)
        .await
        .unwrap();
    assert_provider_reply(answer, "shared");
    assert_eq!(
        upstream.finish().unwrap().line,
        "POST /openai/v1/chat/completions HTTP/1.1"
    );
}

#[rstest]
#[case::configured(None, "own-key")]
#[case::override_key(Some("caller-key"), "caller-key")]
#[tokio::test]
async fn legacy_provider_keeps_selected_base_and_key(
    #[case] key: Option<&str>,
    #[case] expected: &str,
) {
    let response = reply(
        "200 OK",
        &[("content-type", "application/json")],
        r#"{"completions":[{"completion":"Paris.","finish_reason":"stop"}]}"#,
    );
    let upstream = serve(response, Duration::ZERO).unwrap();
    let source = format!(
        "model_list:
  - model_name: chat
    model_info: {{id: shared}}
    litellm_params: {{model: aleph_alpha/luminous-base-control, api_base: 'http://{}/complete', api_key: own-key}}
  - model_name: other
    model_info: {{id: shared}}
    litellm_params: {{model: openai/gpt-4o}}
router_settings: {{num_retries: 0}}", upstream.address
    );
    let environment = BTreeMap::from([(
        "ALEPH_ALPHA_API_BASE".to_owned(),
        "http://127.0.0.1:1/complete".to_owned(),
    )]);
    let state = legacy_state(&source, &environment).await;
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let mut request = chat_request();
    if let Some(value) = key {
        request.insert("api_key".to_owned(), Json::Text(value.to_owned()));
    }
    router.acompletion(request, None, None).await.unwrap();
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.line, "POST /complete HTTP/1.1");
    assert!(
        sent.head
            .to_lowercase()
            .contains(&format!("authorization: bearer {expected}"))
    );
}

async fn legacy_state(source: &str, environment: &BTreeMap<String, String>) -> Arc<ServerState> {
    let loaded = state_from(source, environment);
    let executor = &loaded.executor;
    let mut memory = shared_state(
        Arc::clone(&executor.model_cost),
        executor.client.clone(),
        environment.clone(),
    )
    .unwrap();
    memory.legacy_providers = Arc::new(
        LegacyProviders::load(
            &loaded.config,
            &executor.deployments,
            environment,
            &PythonHooks::new(None),
        )
        .await
        .unwrap(),
    );
    assert!(!memory.legacy_providers.configured["shared"].base);
    Arc::new(ServerState::new(
        &loaded.config,
        Arc::clone(executor),
        Arc::new(memory),
    ))
}

#[rstest]
#[case::us_east(0, "us-east-1")]
#[case::eu_west(1, "eu-west-1")]
#[tokio::test]
async fn bedrock_regions_distinguish_rows_with_the_same_public_identity(
    #[case] index: usize,
    #[case] region: &str,
) {
    let source = "model_list:
  - model_name: chat
    model_info: {id: shared}
    litellm_params: {model: bedrock/chat_completions/test, aws_region_name: us-east-1}
  - model_name: chat
    model_info: {id: shared}
    litellm_params: {model: bedrock/chat_completions/test, aws_region_name: eu-west-1}";
    let state = state_from(source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    let row = &catalog.models[index];
    assert_eq!(
        row.litellm_params["aws_region_name"],
        Json::Text(region.to_owned())
    );
    let mut request = chat_request();
    router
        .parts
        .clients
        .update(&attempt_row(row), &mut request)
        .unwrap();
    assert_eq!(request[STARTUP_INDEX], Json::Number(Number::from(index)));
    let selected = &state.executor.deployments[index];
    assert_eq!(selected.model_id, "shared");
    let (calls, _) = target(&state)
        .picker
        .attempt_calls(selected, &request)
        .await
        .unwrap();
    let runtime = calls.anthropic.bedrock.as_ref().unwrap();
    assert_eq!(identity(&runtime.ids, Some("shared")), Some(0_usize));
    let position = identity(&runtime.ids, calls.bedrock_key.as_deref()).unwrap();
    assert_eq!(position, index);
    let settings = &runtime.settings.deployments[position];
    assert_eq!(settings.region_name.as_deref(), Some(region));
}

#[tokio::test]
async fn streaming_bedrock_uses_the_first_row_and_reports_the_public_id() {
    let events =
        "data: {\"choices\":[{\"delta\":{\"content\":\"bedrock-stream\"}}]}\n\ndata: [DONE]\n\n";
    let response = reply("200 OK", &[("content-type", "text/event-stream")], events);
    let upstream = serve(response, Duration::ZERO).unwrap();
    let source = format!(
        "model_list:
  - model_name: chat
    model_info: {{id: shared}}
    litellm_params: {{model: bedrock/chat_completions/test, aws_access_key_id: file-access, aws_secret_access_key: file-secret, aws_session_token: file-token, api_base: 'http://{}', aws_region_name: us-east-1}}
  - model_name: other
    model_info: {{id: shared}}
    litellm_params: {{model: bedrock/chat_completions/test, aws_access_key_id: sibling-access, aws_secret_access_key: sibling-secret, aws_region_name: us-west-2, mock_response: unrelated}}
router_settings: {{num_retries: 0}}",
        upstream.address
    );
    let state = state_from(&source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let mut request = chat_request();
    request.insert("stream".to_owned(), Json::Bool(true));
    let overrides: RequestMap = serde_json::from_str(r#"{"aws_access_key_id":"override-access","aws_secret_access_key":"override-secret","aws_session_token":"override-token","aws_region_name":"eu-west-1"}"#).unwrap();
    request.extend(overrides);
    let AsyncAnswer::Stream(mut stream) = router.acompletion(request, None, None).await.unwrap()
    else {
        panic!("expected a streamed Bedrock answer")
    };
    assert_eq!(
        stream.hidden_params()["model_id"],
        Json::Text("shared".to_owned())
    );
    let mut chunks = Vec::new();
    while let Some(chunk) = stream.next_chunk().await.unwrap() {
        chunks.push(chunk);
    }
    stream.close().await;
    assert!(
        serde_json::to_string(&chunks)
            .unwrap()
            .contains("bedrock-stream")
    );
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.line, "POST /openai/v1/chat/completions HTTP/1.1");
    let headers = sent.head.to_ascii_lowercase();
    assert!(headers.contains("credential=file-access/"));
    assert!(headers.contains("/us-east-1/bedrock/aws4_request"));
    assert!(headers.contains("x-amz-security-token: file-token"));
    assert!(!sent.body.contains("override-secret"));
}

#[tokio::test]
async fn live_bedrock_row_cannot_inherit_the_startup_aws_credentials() {
    let source = "model_list:
  - model_name: chat
    model_info: {id: shared, db_model: true}
    litellm_params: {model: bedrock/chat_completions/test, aws_access_key_id: file-only, aws_region_name: us-east-1}";
    let state = state_from(source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    let mut live = attempt_row(&catalog.models[0]);
    live.litellm_params.shift_remove("aws_access_key_id");
    live.litellm_params.shift_remove("aws_region_name");
    let mut request = chat_request();
    router.parts.clients.update(&live, &mut request).unwrap();
    assert_eq!(request[STARTUP_INDEX], Json::Null);
    request.extend(live.litellm_params);
    let chat = target(&state);
    let selected = chat.picker.pick(&request).unwrap();
    let (calls, _) = chat
        .picker
        .attempt_calls(&selected, &request)
        .await
        .unwrap();
    let runtime = calls.anthropic.bedrock.as_ref().unwrap();
    let position = identity(&runtime.ids, calls.bedrock_key.as_deref()).unwrap();
    assert!(runtime.settings.deployments[0].access_key_id.is_some());
    let resolved = &runtime.settings.deployments[position];
    assert!(resolved.access_key_id.is_none());
    assert!(resolved.region_name.is_none());
    assert_eq!(selected.model_id, "shared");
}

#[tokio::test]
async fn bedrock_numeric_references_keep_the_original_id_and_runtime() {
    let source = "model_list:
  - model_name: chat
    rpm: 20
    tpm: 700
    litellm_params: {model: bedrock/chat_completions/test, timeout: os.environ/WAIT, rpm: 17, itpm: os.environ/WAIT, weight: os.environ/WAIT, aws_region_name: us-east-1}";
    let state = state_from(
        source,
        &BTreeMap::from([("WAIT".to_owned(), "30".to_owned())]),
    );
    let mut parts = RouterParts::from_config(&state.config, false, RouterConstruction::default());
    let row = &mut parts.entries[0];
    let loaded = chat_params(&state.config, 0).unwrap();
    let count = Json::Number(Number::from(30_u32));
    assert_eq!(loaded["itpm"], count);
    assert_eq!(loaded["weight"], count);
    row.litellm_params.insert("itpm".to_owned(), count.clone());
    row.litellm_params.insert("weight".to_owned(), count);
    row.extra = serde_json::from_str(r#"{"rpm":20,"tpm":700}"#).unwrap();
    row.litellm_params.insert(
        "aws_region_name".to_owned(),
        Json::Text("us-east-1".to_owned()),
    );
    let generated = parts.generated_ids[0].clone().unwrap();
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    let spec = &catalog.models[0];
    assert_eq!(spec.id(), Some(generated.as_str()));
    assert_eq!(
        spec.litellm_params["timeout"],
        serde_json::from_str::<Json>("30.0").unwrap()
    );
    assert_eq!(
        spec.litellm_params["rpm"],
        Json::Number(Number::from(17_u32))
    );
    assert_eq!(
        spec.litellm_params["tpm"],
        Json::Number(Number::from(700_u32))
    );
    let router = router_completion(&state).unwrap().completion;
    let mut request = chat_request();
    router
        .parts
        .clients
        .update(&attempt_row(spec), &mut request)
        .unwrap();
    assert_eq!(request[STARTUP_INDEX], Json::Number(Number::from(0_u32)));
    let selected = &state.executor.deployments[0];
    assert_eq!(selected.model_id, generated);
    let (calls, _) = target(&state)
        .picker
        .attempt_calls(selected, &request)
        .await
        .unwrap();
    let runtime = calls.anthropic.bedrock.as_ref().unwrap();
    let position = identity(&runtime.ids, calls.bedrock_key.as_deref()).unwrap();
    assert_eq!(
        runtime.settings.deployments[position]
            .region_name
            .as_deref(),
        Some("us-east-1")
    );
}

#[tokio::test]
async fn identical_concatenated_parameters_cannot_share_a_mock() {
    let source = "model_list:
  - model_name: chat
    litellm_params: {model: openai/gpt-4o, api_base: 'https://one.example/v1', mock_response: old}
  - model_name: chat
    litellm_params: {model: openai/gpt-4o, api_base: 'https://one.example/v1mock_responseold'}";
    let state = state_from(source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    let first = &catalog.models[0];
    let real = &catalog.models[1];
    assert_eq!(
        generate_model_id("chat", &first.litellm_params),
        generate_model_id("chat", &real.litellm_params)
    );
    assert_eq!(first.id(), real.id());
    let mut request = chat_request();
    router
        .parts
        .clients
        .update(&attempt_row(real), &mut request)
        .unwrap();
    assert_eq!(request[STARTUP_INDEX], Json::Number(Number::from(1_u32)));
    let (calls, _) = target(&state)
        .picker
        .attempt_calls(&state.executor.deployments[1], &request)
        .await
        .unwrap();
    assert!(calls.executor.mock.responses.is_empty());
}

#[rstest]
#[case::live(true, "bedrock/chat_completions/test")]
#[case::request_override(false, "bedrock/chat_completions/test")]
#[case::mantle_override(false, "bedrock_mantle/test")]
#[tokio::test]
async fn bedrock_signs_with_the_effective_aws_settings(#[case] live: bool, #[case] model: &str) {
    let upstream = answering();
    let source = format!("model_list:
  - model_name: chat
    model_info: {{id: shared, db_model: true}}
    litellm_params: {{model: {model}, api_base: 'http://{}', aws_access_key_id: file-access, aws_secret_access_key: file-secret, aws_region_name: us-east-1}}
router_settings: {{num_retries: 0}}", upstream.address);
    let state = state_from(&source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let mut request = chat_request();
    let settings: RequestMap = serde_json::from_str(r#"{"aws_access_key_id":"chosen-access","aws_secret_access_key":"chosen-secret","aws_session_token":"chosen-token","aws_region_name":"eu-west-1"}"#).unwrap();
    if live {
        let handle = state.shared.router.get().unwrap();
        let mut catalog = (*handle.catalog_snapshot()).clone();
        catalog.models[0].litellm_params.extend(settings);
        *handle.catalog.write().unwrap() = Arc::new(catalog);
    } else {
        request.extend(settings);
        request.insert(
            "aws_sts_endpoint".to_owned(),
            Json::Text("://untrusted".to_owned()),
        );
    }
    let answer = router.acompletion(request, None, None).await.unwrap();
    assert_provider_reply(answer, "shared");
    assert_selected_signature(&upstream.finish().unwrap());
}

#[tokio::test]
async fn converse_signs_with_request_credentials() {
    let body = r#"{"output":{"message":{"role":"assistant","content":[{"text":"converse answer"}]}},"stopReason":"end_turn","usage":{"inputTokens":3,"outputTokens":2,"totalTokens":5}}"#;
    let upstream = serve(
        reply("200 OK", &[("content-type", "application/json")], body),
        Duration::ZERO,
    )
    .unwrap();
    let source = format!("model_list:
  - model_name: chat
    model_info: {{id: shared}}
    litellm_params: {{model: bedrock/converse/test, api_base: 'http://{}', aws_access_key_id: file-access, aws_secret_access_key: file-secret, aws_region_name: us-east-1}}
router_settings: {{num_retries: 0}}", upstream.address);
    let state = state_from(&source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let mut request = chat_request();
    let overrides: RequestMap = serde_json::from_str(r#"{"aws_access_key_id":"chosen-access","aws_secret_access_key":"chosen-secret","aws_session_token":"chosen-token","aws_region_name":"eu-west-1"}"#).unwrap();
    request.extend(overrides);
    let AsyncAnswer::Response(answer) = router.acompletion(request, None, None).await.unwrap()
    else {
        panic!("expected a buffered Converse reply");
    };
    assert!(
        serde_json::to_string(&answer)
            .unwrap()
            .contains("converse answer")
    );
    assert_selected_signature(&upstream.finish().unwrap());
}

fn assert_selected_signature(sent: &Request) {
    let fields = sent
        .head
        .lines()
        .filter_map(|line| line.split_once(": "))
        .map(|(key, value)| (key.to_ascii_lowercase(), value))
        .collect::<BTreeMap<_, _>>();
    let time = NaiveDateTime::parse_from_str(fields["x-amz-date"], "%Y%m%dT%H%M%SZ").unwrap();
    let path = sent.line.split_ascii_whitespace().nth(1).unwrap();
    let expected = sign_aws_json_post(JsonPost {
        service_name: "bedrock",
        region: Some("eu-west-1"),
        url: &format!("http://{}{path}", fields["host"]),
        body: &sent.body,
        headers: &[("content-type".to_owned(), fields["content-type"].to_owned())],
        credentials: &Credentials {
            access_key_id: SecretString::from("chosen-access"),
            secret_access_key: SecretString::from("chosen-secret"),
            session_token: Some(SecretString::from("chosen-token")),
        },
        now: SystemTime::from(time.and_utc()),
    })
    .unwrap();
    let signature = expected
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        .unwrap();
    assert_eq!(fields["authorization"], signature.1);
    let headers = sent.head.to_lowercase();
    assert!(headers.contains("authorization: aws4-hmac-sha256 credential=chosen-access/"));
    assert!(headers.contains("/eu-west-1/bedrock/aws4_request"));
    assert!(headers.contains("x-amz-security-token: chosen-token"));
    assert!(!sent.body.contains("chosen-secret"));
    assert!(!sent.body.contains(STARTUP_INDEX));
    assert!(!headers.contains("file-access"));
}
