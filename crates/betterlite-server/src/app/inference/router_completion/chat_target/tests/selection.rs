use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::mock_response::MockResponse;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::Deployment;
use rstest::rstest;
use serde_json::Number;

use super::{
    AsyncAnswer, DeploymentSpec, LoggedTarget, RouterCompletion, answering, assert_bearer,
    installed, target,
};
use crate::app::inference::router_completion::identity::catalog::installed_rows;
use crate::app::inference::router_completion::identity::{STARTUP_INDEX, startup_ids};
use crate::app::inference::router_completion::router_completion;
use crate::app::inference::router_completion::tests::{chat_request, install_router, state_from};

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
    let calls = target(&state)
        .picker
        .attempt_calls("shared", &request)
        .await
        .unwrap();
    assert_eq!(
        calls.executor.mock.responses["shared"],
        MockResponse::Text(reply.to_owned())
    );
}

#[tokio::test]
async fn a_unique_row_reuses_the_startup_client_unless_tls_changes() {
    let state = installed("127.0.0.1:1".parse().unwrap());
    let chat = target(&state);
    let mut request = RequestMap::new();
    request.insert(STARTUP_INDEX.to_owned(), Json::Number(Number::from(0_u32)));
    let shared = chat
        .picker
        .attempt_calls("dep-one", &request)
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&shared, &chat.picker.client.calls));
    request.insert("ssl_verify".to_owned(), Json::Bool(false));
    let changed = chat
        .picker
        .attempt_calls("dep-one", &request)
        .await
        .unwrap();
    assert!(!Arc::ptr_eq(&changed, &shared));
    let again = chat
        .picker
        .attempt_calls("dep-one", &request)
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
    let calls = chat.picker.attempt_calls("shared", &request).await.unwrap();
    assert!(calls.executor.mock.responses.is_empty());
    assert!(calls.executor.client.deployments.is_empty());
}

#[rstest]
#[case::group("other", "openai/gpt-4o", "key", "https://one.example")]
#[case::model("chat", "openai/gpt-4o-mini", "key", "https://one.example")]
#[case::base("chat", "openai/gpt-4o", "key", "https://two.example")]
#[case::credential("chat", "openai/gpt-4o", "new", "https://one.example")]
fn preinstalled_replacement_cannot_claim_file_settings(
    #[case] group: &str,
    #[case] model: &str,
    #[case] key: &str,
    #[case] base: &str,
) {
    let source = "model_list:
  - model_name: chat
    model_info: {id: shared, db_model: true}
    litellm_params: {model: openai/gpt-4o, api_base: https://one.example, api_key: key}";
    let state = state_from(source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let mut catalog = (*state.shared.router.get().unwrap().catalog_snapshot()).clone();
    let row = &mut catalog.models[0];
    row.model_name = group.to_owned();
    row.litellm_params = serde_json::from_str(&format!(
        r#"{{"model":"{model}","api_base":"{base}","api_key":"{key}"}}"#
    ))
    .unwrap();
    let ids = startup_ids(&state.config);
    assert!(installed_rows(&state.config, &catalog, &ids).is_empty());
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
    let selected = chat.picker.attempt_calls("shared", &request).await.unwrap();
    assert!(selected.executor.mock.responses.is_empty());
    assert!(selected.executor.client.network_mock);
    request.insert("ssl_verify".to_owned(), Json::Bool(false));
    let changed = chat.picker.attempt_calls("shared", &request).await.unwrap();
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
    router
        .parts
        .clients
        .update(&expanded, &mut request)
        .unwrap();
    assert_eq!(request[STARTUP_INDEX], Json::Number(Number::from(0_u32)));
    let chat = target(&state);
    let calls = chat
        .picker
        .attempt_calls("pattern", &request)
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&calls, &chat.picker.client.calls));
}
