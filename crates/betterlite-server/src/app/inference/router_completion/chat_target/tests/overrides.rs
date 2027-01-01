use std::collections::BTreeMap;

use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::target::CallTarget as _;
use betterlite_sdk::router_completion::types::Selection;
use rstest::rstest;
use serde_json::Number;
use tokio::fs::write;

use super::identities::assert_provider_reply;
use super::{answering, attempt, live_state, target};
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::completion_target::targets::DeploymentPick as _;
use crate::app::inference::router_completion::identity::STARTUP_INDEX;
use crate::app::inference::router_completion::router_completion;
use crate::app::inference::router_completion::tests::{chat_request, install_router, state_from};

const AZURE_PATH: &str =
    "POST /openai/deployments/production/chat/completions?api-version=2024-06-01 HTTP/1.1";

#[tokio::test]
async fn azure_wildcard_uses_the_logged_deployment() {
    let upstream = answering();
    let source = format!("litellm_settings: {{api_version: '2024-06-01'}}
model_list:
  - model_name: alias/*
    model_info: {{id: pattern}}
    litellm_params: {{model: '*', custom_llm_provider: azure, api_base: 'http://{}', api_key: trusted}}", upstream.address);
    let state = state_from(&source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let mut request = chat_request();
    let options: RequestMap = serde_json::from_str(
        r#"{"model":"alias/staging","custom_llm_provider":"anthropic","deployment_id":"production",
        "extra_body":{"model":"staging","private":true,"vendor_flag":"caller"},"additional_drop_params":["private"]}"#,
    ).unwrap();
    request.extend(options);
    let handle = logging(0.0);
    let answer = router
        .acompletion(request, Some(&handle), None)
        .await
        .unwrap();
    assert_provider_reply(answer, "pattern");
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.line, AZURE_PATH);
    let body: RequestMap = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(body["model"], Json::Text("production".to_owned()));
    assert_eq!(body["vendor_flag"], Json::Text("caller".to_owned()));
    assert!(!body.contains_key("private"));
    let logged = handle.state.lock().unwrap();
    assert_eq!(logged.model, "production");
    assert_eq!(logged.custom_llm_provider.as_deref(), Some("azure"));
}

#[tokio::test]
async fn direct_deployment_id_uses_azure_for_the_dispatch_key() {
    let upstream = answering();
    let source = "model_list: []\nlitellm_settings: {api_version: '2024-06-01'}";
    let state = state_from(source, &BTreeMap::new());
    let chat = target(&state);
    let request = attempt(&format!(
        r#","deployment_id":"production","api_base":"http://{}","api_key":"trusted""#,
        upstream.address
    ));
    let picked = chat.picker.pick(&request).unwrap();
    assert_eq!(picked.model_id, "production");
    chat.call(request, None).await.unwrap();
    assert_eq!(upstream.finish().unwrap().line, AZURE_PATH);
}

async fn pick_pattern(source: &str, model: &str, options: &str) -> ChatDeployment {
    let state = state_from(source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let mut request = chat_request();
    request.insert("model".to_owned(), Json::Text(model.to_owned()));
    request.extend(serde_json::from_str::<RequestMap>(options).unwrap());
    let selection = Selection(model, &request["messages"], None, &request, None, None);
    let selected = router.parts.routing.select(&selection).await.unwrap();
    router
        .parts
        .clients
        .update(&selected, &mut request)
        .unwrap();
    assert_eq!(request[STARTUP_INDEX], Json::Number(Number::from(0_u32)));
    request.shift_remove("model");
    let mut merged = selected.litellm_params;
    merged.extend(request);
    target(&state).picker.pick(&merged).unwrap()
}

#[rstest]
#[case::qualified(
    "vertex_ai/*",
    "vertex_ai/*, custom_llm_provider: vertex_ai",
    "vertex_ai/1234567890",
    "{}",
    "vertex_ai/1234567890"
)]
#[case::overridden(
    "alias/*",
    "'*'",
    "alias/1234567890",
    r#"{"custom_llm_provider":"vertex_ai"}"#,
    "1234567890"
)]
#[tokio::test]
async fn vertex_pattern_keeps_the_gemini_route(
    #[case] group: &str,
    #[case] listed: &str,
    #[case] model: &str,
    #[case] options: &str,
    #[case] expected: &str,
) {
    let source = format!("model_list:
  - model_name: {group}
    model_info: {{id: pattern}}
    litellm_params: {{model: {listed}, vertex_project: tenant, vertex_location: us-central1, base_model: gemini-2.0-flash}}");
    let picked = pick_pattern(&source, model, options).await;
    assert_eq!(picked.litellm_model, expected);
    assert!(picked.api_base.is_empty());
    assert_eq!(picked.vertex_project.as_deref(), Some("tenant"));
    assert_eq!(picked.vertex_location.as_deref(), Some("us-central1"));
    assert_eq!(
        picked.base_model,
        Some(Json::Text("gemini-2.0-flash".to_owned()))
    );
}

#[tokio::test]
async fn inferred_openai_pattern_resolves_the_expanded_claude_model() {
    let source = "model_list:
  - model_name: alias/*
    model_info: {id: pattern}
    litellm_params: {model: '*', api_base: 'https://provider.test', api_key: trusted}";
    let picked = pick_pattern(
        source,
        "alias/anthropic/claude-2",
        r#"{"custom_llm_provider":"openai"}"#,
    )
    .await;
    assert_eq!(picked.litellm_model, "claude-2");
    assert_eq!(
        picked.provider,
        Provider::Unsupported {
            model: "anthropic_text/claude-2".to_owned()
        }
    );
    assert_eq!(
        picked.endpoint.as_str(),
        "https://provider.test/v1/complete"
    );
}

#[rstest]
#[case::replaced(
    r#"{"additional_drop_params":["top_p"],"extra_body":{"vendor_flag":"caller"}}"#,
    r#"{"temperature":0.5,"vendor_flag":"caller"}"#
)]
#[case::cleared(
    r#"{"additional_drop_params":[],"extra_body":{}}"#,
    r#"{"temperature":0.5,"top_p":0.75}"#
)]
#[case::configured("{}", r#"{"top_p":0.75,"vendor_flag":"configured"}"#)]
#[tokio::test]
async fn openai_override_sends_the_merged_parameters(
    #[case] options: &str,
    #[case] expected: &str,
    #[values("custom_llm_provider: anthropic, ", "")] configured: &str,
) {
    let upstream = answering();
    let source = format!("model_list:
  - model_name: alias/*
    model_info: {{id: pattern}}
    litellm_params: {{model: '*', {configured}api_base: 'http://{}/v1', api_key: trusted, additional_drop_params: [temperature], extra_body: {{vendor_flag: configured}}, use_xai_oauth: true}}", upstream.address);
    let state = state_from(&source, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let mut request = chat_request();
    request.extend(serde_json::from_str::<RequestMap>(
        r#"{"model":"alias/gpt-4o","custom_llm_provider":"openai","user":"os.environ/UNSET_USER","temperature":0.5,"top_p":0.75}"#,
    ).unwrap());
    request.extend(serde_json::from_str::<RequestMap>(options).unwrap());
    let answer = router.acompletion(request, None, None).await.unwrap();
    assert_provider_reply(answer, "pattern");
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/chat/completions HTTP/1.1");
    let mut body: RequestMap = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(body["user"], Json::Text("os.environ/UNSET_USER".to_owned()));
    assert!(!body.contains_key("use_xai_oauth"));
    body.retain(|name, _| matches!(name.as_str(), "temperature" | "top_p" | "vendor_flag"));
    assert_eq!(body, serde_json::from_str::<RequestMap>(expected).unwrap());
}

#[rstest]
#[tokio::test]
async fn keyless_xai_override_uses_the_configured_login(
    #[values("true", "os.environ/LOGIN")] login: &str,
) {
    let tokens = tempfile::tempdir().unwrap();
    write(
        tokens.path().join("auth.json"),
        br#"{"access_token":"stored","expires_at":4102444800}"#,
    )
    .await
    .unwrap();
    let upstream = answering();
    let base = format!("http://{}/v1", upstream.address);
    let source = format!(
        "model_list:
  - model_name: alias/*
    model_info: {{id: pattern}}
    litellm_params: {{model: '*', api_base: '{base}', use_xai_oauth: {login}}}"
    );
    let environment = BTreeMap::from([
        ("LOGIN".to_owned(), "1".to_owned()),
        ("XAI_OAUTH_API_BASE".to_owned(), base),
        (
            "XAI_OAUTH_TOKEN_DIR".to_owned(),
            tokens.path().display().to_string(),
        ),
    ]);
    let state = live_state(&source, &environment);
    assert!(!state.executor.deployments[0].use_xai_oauth);
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let mut request = chat_request();
    request.insert("model".to_owned(), Json::Text("alias/grok-4".to_owned()));
    request.insert(
        "custom_llm_provider".to_owned(),
        Json::Text("xai".to_owned()),
    );
    let answer = router.acompletion(request, None, None).await.unwrap();
    assert_provider_reply(answer, "pattern");
    let sent = upstream.finish().unwrap();
    assert!(sent.head.contains("Bearer stored"));
    assert!(!sent.body.contains("use_xai_oauth"));
}

#[tokio::test]
async fn caller_can_disable_oauth_on_an_xai_override() {
    let source = "model_list:
  - model_name: alias/*
    model_info: {id: pattern}
    litellm_params: {model: '*', use_xai_oauth: true}";
    let picked = pick_pattern(
        source,
        "alias/grok-4",
        r#"{"custom_llm_provider":"xai","use_xai_oauth":false}"#,
    )
    .await;
    assert!(!picked.use_xai_oauth);
}

#[tokio::test]
async fn wildcard_options_stay_literal_outside_the_sdk_body() {
    let source = "model_list:
  - model_name: alias/*
    model_info: {id: pattern}
    litellm_params: {model: '*', custom_llm_provider: anthropic, drop_params: true, extra_body: {vendor_flag: configured}}";
    let picked = pick_pattern(
        source,
        "alias/gpt-4o",
        r#"{"custom_llm_provider":"openai","drop_params":false,"additional_drop_params":["extra_body.private"],
        "prompt_cache_retention":"os.environ/LITERAL","base_model":"gpt-4o","extra_body":null,
        "reasoning":{"effort":"low"},"output_config":{"effort":"high"}}"#,
    ).await;
    assert_eq!(picked.drop_policy.drop_params, Some(false));
    assert_eq!(
        picked.drop_policy.additional_drop_params,
        ["extra_body.private"]
    );
    assert_eq!(picked.base_model, Some(Json::Text("gpt-4o".to_owned())));
    let params = picked.request_params;
    assert_eq!(
        params.extra_body,
        Some(serde_json::from_str::<Json>(r#"{"vendor_flag":"configured"}"#).unwrap())
    );
    assert_eq!(
        params.prompt_cache_retention.as_deref(),
        Some("os.environ/LITERAL")
    );
    assert_eq!(
        params.reasoning,
        Some(serde_json::from_str::<Json>(r#"{"effort":"low"}"#).unwrap())
    );
    assert_eq!(
        params.output_config,
        Some(serde_json::from_str::<Json>(r#"{"effort":"high"}"#).unwrap())
    );
}

#[tokio::test]
async fn invalid_override_drop_list_names_the_field() {
    let source = "model_list:
  - model_name: alias/*
    model_info: {id: pattern}
    litellm_params: {model: '*', custom_llm_provider: anthropic}";
    let state = state_from(source, &BTreeMap::new());
    let request = attempt(
        r#","model_info":{"id":"pattern"},"custom_llm_provider":"openai","additional_drop_params":[1]"#,
    );
    let error = target(&state).picker.pick(&request).unwrap_err();
    assert!(error.to_string().contains("additional_drop_params"));
}
