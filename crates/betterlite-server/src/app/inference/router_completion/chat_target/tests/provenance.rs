#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::{Deployment, Selection};
use rstest::rstest;
use serde_json::Number;

use super::answering;
use super::identities::assert_provider_reply;
use crate::app::inference::router_completion::identity::STARTUP_INDEX;
use crate::app::inference::router_completion::router_completion;
use crate::app::inference::router_completion::tests::{chat_request, install_router, state_from};

#[rstest]
#[case::ordinary(0)]
#[case::database(1)]
fn database_flag_distinguishes_startup_rows(#[case] index: usize) {
    let source = "model_list:
  - model_name: chat
    model_info: {id: shared, db_model: false}
    litellm_params: {model: bedrock/chat_completions/test, aws_region_name: us-east-1}
  - model_name: chat
    model_info: {id: shared, db_model: true}
    litellm_params: {model: bedrock/chat_completions/test, aws_region_name: us-east-1}";
    let state = state_from(source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    assert_eq!(
        catalog.models[0].litellm_params,
        catalog.models[1].litellm_params
    );
    let row = &catalog.models[index];
    let picked = Deployment {
        model_name: row.model_name.clone(),
        litellm_params: row.litellm_params.clone(),
        model_info: row.model_info.clone(),
    };
    let router = router_completion(&state).unwrap().completion;
    let mut request = chat_request();
    router.parts.clients.update(&picked, &mut request).unwrap();
    assert_eq!(request[STARTUP_INDEX], Json::Number(Number::from(index)));
}

#[tokio::test]
async fn bare_model_keeps_the_provider_wildcard_row() {
    let upstream = answering();
    let source = format!("model_list:
  - model_name: openai/*
    model_info: {{id: wildcard}}
    litellm_params: {{model: openai/*, ssl_verify: false, api_base: 'http://{}/v1', api_key: trusted}}", upstream.address);
    let state = state_from(&source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let mut request = named_request("gpt-4o");
    let selection = Selection("gpt-4o", &request["messages"], None, &request, None, None);
    let selected = router.parts.routing.select(&selection).await.unwrap();
    assert_eq!(
        selected.litellm_params["model"],
        Json::Text("openai/gpt-4o".to_owned())
    );
    router
        .parts
        .clients
        .update(&selected, &mut request)
        .unwrap();
    assert_eq!(request[STARTUP_INDEX], Json::Number(Number::from(0_u32)));
    let answer = router
        .acompletion(named_request("gpt-4o"), None, None)
        .await
        .unwrap();
    assert_provider_reply(answer, "wildcard");
    let sent = upstream.finish().unwrap();
    assert!(sent.body.contains(r#""model":"gpt-4o""#));
}

#[tokio::test]
async fn priority_group_keeps_the_bedrock_startup_row() {
    let upstream = answering();
    let source = format!("model_list:
  - model_name: chat
    model_info: {{id: configured}}
    litellm_params: {{model: bedrock/chat_completions/test, api_base: 'http://{}', api_key: trusted, aws_region_name: us-east-1, aws_sts_endpoint: 'https://sts.example.test', order: 9}}
router_settings:
  num_retries: 0
  routing_groups:
    - group_name: priority
      models: [chat]
      routing_strategy: priority
      model_priorities: {{chat: 2}}", upstream.address);
    let state = state_from(&source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let mut request = named_request("priority");
    let selection = Selection("priority", &request["messages"], None, &request, None, None);
    let selected = router.parts.routing.select(&selection).await.unwrap();
    assert_eq!(
        selected.litellm_params["order"],
        Json::Number(Number::from(2_u32))
    );
    router
        .parts
        .clients
        .update(&selected, &mut request)
        .unwrap();
    assert_eq!(request[STARTUP_INDEX], Json::Number(Number::from(0_u32)));
    let answer = router
        .acompletion(named_request("priority"), None, None)
        .await
        .unwrap();
    assert_provider_reply(answer, "configured");
    upstream.finish().unwrap();
}

fn named_request(model: &str) -> RequestMap {
    let mut request = chat_request();
    request.insert("model".to_owned(), Json::Text(model.to_owned()));
    request
}
