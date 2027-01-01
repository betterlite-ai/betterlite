use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::{
    reply::reply,
    server::{serve as serve_http, serve_each},
};
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::source::{CatalogProvenance, CatalogSnapshot};
use betterlite_server_base::auth_context::testing::caller_through_key_stage;
use rstest::rstest;
use tokio::task::JoinSet;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::{AZURE_SETTINGS, HOSTED_CHAT_REPLY, exchange, sent_json, text_exchange};
use crate::routes::chat::call_hooks::tests::posted;
use crate::routes::completions::tests::config;
use crate::routes::embeddings::tests::router_logging_calls::routed_app;
use crate::routes::tests::executor_and_shared;
use crate::server::application;

#[tokio::test]
async fn azure_metadata_stays_with_the_proxy() {
    let response = reply(
        "200 OK",
        &[("content-type", "application/json")],
        HOSTED_CHAT_REPLY,
    );
    let served = serve_http(response, Duration::ZERO).unwrap();
    let extra = format!("      metadata: {{trace: deployment}}\n{AZURE_SETTINGS}");
    let (app, _state, test) = routed_app("azure/chat-up", served.address, &extra).await;
    let caller = caller_through_key_stage(
        r#"{"api_key":"sk-virtual","user_id":"private-owner","spend":3.25}"#,
    );
    let body = r#"{"model":"routed","prompt":"hello","metadata":{"trace":"private-trace"}}"#;
    let mut request = posted("/v1/completions", body);
    request.extensions_mut().insert(caller);
    let sent = exchange(app, request, served).await.unwrap();
    assert!(sent.line.contains("/chat/completions?api-version="));
    let seen = test.hooks.pre_call_data();
    let metadata = &seen.first().unwrap().as_ref().unwrap()["metadata"];
    assert_eq!(metadata["trace"], "private-trace");
    assert_eq!(metadata["user_api_key_user_id"], "private-owner");
    assert_eq!(metadata["user_api_key_spend"].as_f64(), Some(3.25_f64));
    assert!(!sent.body.contains("metadata"));
    assert!(!sent.body.contains("private-trace"));
    assert!(!sent.body.contains("private-owner"));
    assert!(!sent.body.contains("user_api_key_spend"));
}

#[tokio::test]
async fn azure_preserves_only_explicit_provider_metadata() {
    let extra = format!(
        "      metadata: {{trace: deployment}}\n      extra_body: {{metadata: {{run: example}}, model: hidden, base_model: hidden}}\n{AZURE_SETTINGS}"
    );
    let body = r#"{"model":"routed","prompt":"hello","metadata":{"trace":"private-trace"}}"#;
    let (result, test) =
        text_exchange("stepped", "azure/chat-up", &extra, body, HOSTED_CHAT_REPLY).await;
    let seen = test.hooks.pre_call_data();
    assert_eq!(
        seen.first().unwrap().as_ref().unwrap()["metadata"]["trace"],
        "private-trace"
    );
    let payload = sent_json(result);
    assert_eq!(
        payload["metadata"],
        serde_json::from_str::<JsonValue>(r#"{"run":"example"}"#).unwrap()
    );
    assert_ne!(payload["model"], "hidden");
    assert!(payload.get("base_model").is_none());
}

#[tokio::test]
async fn azure_drops_text_extras_before_merging_the_body() {
    let extra = format!("      best_of: 2\n      echo: true\n{AZURE_SETTINGS}");
    let body = r#"{
        "model":"routed","prompt":"hello","verbosity":"low","drop_params":true,"logprobs":3,
        "guided_choice":["a","b"],"guided_json":{"type":"object","description":"remove"},
        "additional_drop_params":["echo","guided_choice","extra_body.guided_json.description"]
    }"#;
    let (result, _test) =
        text_exchange("stepped", "azure/chat-up", &extra, body, HOSTED_CHAT_REPLY).await;
    let payload = sent_json(result);
    assert_eq!(payload["best_of"], 2_i64);
    assert_eq!(payload["logprobs"], 3_i64);
    assert_eq!(payload["guided_json"]["type"], "object");
    assert!(payload["guided_json"].get("description").is_none());
    assert!(payload.get("echo").is_none(), "{payload}");
    assert!(payload.get("guided_choice").is_none(), "{payload}");
    assert!(payload.get("verbosity").is_none(), "{payload}");
    assert!(payload.get("additional_drop_params").is_none(), "{payload}");
    assert!(payload.get("drop_params").is_none(), "{payload}");
}

#[rstest]
#[case::configured("stepped", "gpt-5", "")]
#[case::caller_overrides("stepped", "o3-mini", r#","base_model":"gpt-5""#)]
#[case::bare_model_info("bare", "null", r#","model_info":{"base_model":"gpt-5"}"#)]
#[tokio::test]
async fn azure_base_model_selects_capabilities(
    #[case] route: &str,
    #[case] base: &str,
    #[case] supplied: &str,
) {
    let extra = format!("      base_model: {base}\n{AZURE_SETTINGS}");
    let body = format!(
        r#"{{"model":"routed","prompt":"hello","verbosity":"low","allowed_openai_params":[]{supplied}}}"#
    );
    let (result, _test) =
        text_exchange(route, "azure/chat-up", &extra, &body, HOSTED_CHAT_REPLY).await;
    let sent = result.unwrap();
    assert!(sent.line.contains("/deployments/chat-up/"), "{}", sent.line);
    let payload: JsonValue = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(payload["verbosity"], "low");
    assert!(payload.get("base_model").is_none(), "{payload}");
    assert!(payload.get("model_info").is_none(), "{payload}");
}

#[tokio::test]
async fn azure_maps_allowlisted_gpt5_tokens() {
    let extra = format!(
        "      base_model: gpt-5\n      allowed_openai_params: [max_tokens]\n{AZURE_SETTINGS}"
    );
    let body = r#"{"model":"routed","prompt":"hello","verbosity":"low","max_tokens":42}"#;
    let (result, _test) =
        text_exchange("stepped", "azure/chat-up", &extra, body, HOSTED_CHAT_REPLY).await;
    let payload = sent_json(result);
    assert_eq!(payload["max_completion_tokens"], 42_i64);
    assert_eq!(payload["verbosity"], "low");
    assert!(payload.get("max_tokens").is_none());
    assert!(payload.get("base_model").is_none());
    assert!(payload.get("allowed_openai_params").is_none());
}

#[rstest]
#[case::default_effort_none("gpt-5.1", "0.5")]
#[case::bare_default("gpt-5.2", "0.5")]
#[case::default_temperature("o3-mini", "1")]
#[tokio::test]
async fn azure_keeps_supported_reasoning_values(#[case] base: &str, #[case] temperature: &str) {
    let extra = format!("      base_model: {base}\n{AZURE_SETTINGS}");
    let body = format!(
        r#"{{"model":"routed","prompt":"hello","max_tokens":7,"temperature":{temperature},"allowed_openai_params":[]}}"#
    );
    let (result, _test) =
        text_exchange("stepped", "azure/chat-up", &extra, &body, HOSTED_CHAT_REPLY).await;
    let payload = sent_json(result);
    assert_eq!(payload["max_completion_tokens"], 7_i64);
    assert_eq!(
        payload["temperature"],
        serde_json::from_str::<JsonValue>(temperature).unwrap()
    );
    assert!(payload.get("max_tokens").is_none());
    assert!(payload.get("base_model").is_none());
}

#[tokio::test]
async fn azure_base_model_adds_sampling_support() {
    let extra = format!("      base_model: gpt-5.1\n{AZURE_SETTINGS}");
    let body = r#"{"model":"routed","prompt":"hello","top_p":0.5,"allowed_openai_params":[]}"#;
    let (result, _test) =
        text_exchange("stepped", "azure/chat-up", &extra, body, HOSTED_CHAT_REPLY).await;
    let payload = sent_json(result);
    assert_eq!(payload["top_p"].as_f64(), Some(0.5_f64));
    assert!(payload.get("base_model").is_none());
}

#[tokio::test]
async fn azure_validation_retains_deployment_sampling_support() {
    let extra = format!("      base_model: gpt-5\n{AZURE_SETTINGS}");
    let body = r#"{"model":"routed","prompt":"hello","top_p":0.5,"drop_params":false,"allowed_openai_params":[]}"#;
    let (result, _test) =
        text_exchange("stepped", "azure/gpt-5.1", &extra, body, HOSTED_CHAT_REPLY).await;
    let payload = sent_json(result);
    assert!(payload.get("top_p").is_none());
    assert!(payload.get("base_model").is_none());
}

#[tokio::test]
async fn azure_empty_hint_uses_the_deployment_family() {
    let body = r#"{"model":"routed","prompt":"hello","base_model":"","max_tokens":12}"#;
    let (result, _test) = text_exchange(
        "stepped",
        "azure/gpt-5",
        AZURE_SETTINGS,
        body,
        HOSTED_CHAT_REPLY,
    )
    .await;
    let payload = sent_json(result);
    assert_eq!(payload["max_completion_tokens"], 12_i64);
    assert!(payload.get("max_tokens").is_none());
    assert!(payload.get("base_model").is_none());
}

#[rstest]
#[case::reject(false)]
#[case::drop(true)]
#[tokio::test]
async fn azure_checks_allowlisted_gpt5_temperature(#[case] drop_params: bool) {
    let extra = format!(
        "      base_model: gpt-5\n      allowed_openai_params: [temperature]\n{AZURE_SETTINGS}"
    );
    let body = format!(
        r#"{{"model":"routed","prompt":"hello","verbosity":"low","temperature":0.5,"drop_params":{drop_params}}}"#
    );
    let (result, _test) =
        text_exchange("stepped", "azure/chat-up", &extra, &body, HOSTED_CHAT_REPLY).await;
    if drop_params {
        let payload = sent_json(result);
        assert_eq!(payload["verbosity"], "low");
        assert!(payload.get("temperature").is_none());
        assert!(payload.get("drop_params").is_none());
        assert!(payload.get("base_model").is_none());
        assert!(payload.get("allowed_openai_params").is_none());
    } else {
        let Err(answer) = result else {
            panic!("unsupported temperature reached Azure");
        };
        let refused: JsonValue = serde_json::from_str(&answer).unwrap();
        let error = &refused["error"];
        assert!(error["message"].as_str().unwrap().contains("temperature"));
        assert_eq!(error["type"], "None");
        assert_eq!(error.get("param"), Some(&JsonValue::Null));
        assert_eq!(error["code"], "400");
    }
}

#[rstest]
#[case::caller(r#","extra_body":{"temperature":0.6}"#, "0.6", false)]
#[case::caller_and_guided(r#","extra_body":{"temperature":0.6,"guided_choice":["old"],"echo":true},"guided_choice":["new"]"#, "0.6", true)]
#[case::deployment_and_guided(r#","guided_choice":["new"]"#, "0.2", true)]
#[tokio::test]
async fn azure_merges_guided_and_text_extras_after_body_selection(
    #[case] supplied: &str,
    #[case] expected: &str,
    #[case] guided: bool,
) {
    let extra =
        format!("      extra_body: {{temperature: 0.2, deployment_only: true}}\n{AZURE_SETTINGS}");
    let body = format!(
        r#"{{"model":"routed","prompt":"hello","temperature":0.8,"echo":false{supplied}}}"#
    );
    let (result, _test) =
        text_exchange("stepped", "azure/chat-up", &extra, &body, HOSTED_CHAT_REPLY).await;
    let payload = sent_json(result);
    assert_eq!(
        payload["temperature"],
        serde_json::from_str::<JsonValue>(expected).unwrap()
    );
    if guided {
        assert_eq!(payload["guided_choice"][0_usize], "new");
    }
    assert_eq!(payload["echo"], JsonValue::Bool(false));
    assert_eq!(payload.get("deployment_only").is_some(), expected == "0.2");
    assert!(payload.get("extra_body").is_none());
}

#[tokio::test]
async fn azure_extra_body_preserves_provider_overrides() {
    let extra = format!(
        "      extra_body: {{temperature: 0.2, model: hidden, base_model: hidden, allowed_openai_params: [stop], drop_params: true}}\n{AZURE_SETTINGS}"
    );
    let body = r#"{"model":"routed","prompt":"hello","temperature":0.8}"#;
    let (result, _test) =
        text_exchange("stepped", "azure/chat-up", &extra, body, HOSTED_CHAT_REPLY).await;
    let payload = sent_json(result);
    assert_eq!(
        payload["temperature"],
        serde_json::from_str::<JsonValue>("0.2").unwrap()
    );
    assert_ne!(payload["model"], "hidden");
    assert!(payload.get("base_model").is_none());
    assert!(payload.get("allowed_openai_params").is_none());
    assert!(payload.get("drop_params").is_none());
}

#[rstest]
#[case::merged("[]", Some(2), Some(true))]
#[case::nested(r#"["extra_body.echo"]"#, Some(2), None)]
#[case::flat(r#"["echo"]"#, Some(2), None)]
#[case::whole(r#"["extra_body"]"#, None, None)]
#[tokio::test]
async fn azure_merges_text_extras_before_drops(
    #[case] drops: &str,
    #[case] best_of: Option<i64>,
    #[case] echo: Option<bool>,
) {
    let extra = format!(
        "      best_of: 2\n      echo: true\n      extra_body: {{best_of: 5, echo: false}}\n{AZURE_SETTINGS}"
    );
    let body = format!(r#"{{"model":"routed","prompt":"hello","additional_drop_params":{drops}}}"#);
    let (result, _test) =
        text_exchange("stepped", "azure/chat-up", &extra, &body, HOSTED_CHAT_REPLY).await;
    let payload = sent_json(result);
    assert_eq!(payload.get("best_of").and_then(JsonValue::as_i64), best_of);
    assert_eq!(payload.get("echo"), echo.map(JsonValue::Bool).as_ref());
    assert!(payload.get("additional_drop_params").is_none(), "{payload}");
}

#[rstest]
#[case::gpt5("azure/gpt-5", "verbosity")]
#[case::o_series("azure/o3-mini", "reasoning_effort")]
#[tokio::test]
async fn azure_keeps_native_reasoning_options(#[case] model: &str, #[case] name: &str) {
    let body = format!(
        r#"{{"model":"routed","prompt":"hello","{name}":"low","allowed_openai_params":[]}}"#
    );
    let (result, _test) =
        text_exchange("stepped", model, AZURE_SETTINGS, &body, HOSTED_CHAT_REPLY).await;
    assert_eq!(sent_json(result)[name], "low");
}

#[rstest]
#[case::bare_disabled("gpt-5.2", "minimal", false)]
#[case::provider_disabled("gpt-5.5-pro", "low", false)]
#[case::provider_enabled("gpt-5.4", "minimal", true)]
#[tokio::test]
async fn azure_effort_uses_provider_then_bare_flags(
    #[case] base: &str,
    #[case] effort: &str,
    #[case] supported: bool,
) {
    let extra = format!("      base_model: {base}\n{AZURE_SETTINGS}");
    let body = format!(
        r#"{{"model":"routed","prompt":"hello","reasoning_effort":"{effort}","drop_params":true,"allowed_openai_params":[]}}"#
    );
    let (result, _test) =
        text_exchange("stepped", "azure/chat-up", &extra, &body, HOSTED_CHAT_REPLY).await;
    let payload = sent_json(result);
    assert_eq!(
        payload.get("reasoning_effort"),
        supported.then(|| JsonValue::from(effort)).as_ref()
    );
}

#[tokio::test]
async fn azure_rejects_bare_disabled_effort_before_dispatch() {
    let extra = format!("      base_model: gpt-5.2\n{AZURE_SETTINGS}");
    let body =
        r#"{"model":"routed","prompt":"hello","reasoning_effort":"minimal","drop_params":false}"#;
    let (result, _test) =
        text_exchange("stepped", "azure/chat-up", &extra, body, HOSTED_CHAT_REPLY).await;
    let Err(answer) = result else {
        panic!("Azure received an explicitly disabled effort level");
    };
    let refused: JsonValue = serde_json::from_str(&answer).unwrap();
    let error = &refused["error"];
    assert!(error["message"].as_str().unwrap().contains("minimal"));
    assert_eq!(error["type"], "None");
    assert_eq!(error.get("param"), Some(&JsonValue::Null));
    assert_eq!(error["code"], "400");
}

#[tokio::test]
async fn azure_chat_renames_max_tokens_without_reasoning() {
    let extra = format!("      base_model: gpt-5-chat\n{AZURE_SETTINGS}");
    let body = r#"{"model":"routed","prompt":"hello","max_tokens":42,"allowed_openai_params":[]}"#;
    let (result, _test) =
        text_exchange("stepped", "azure/chat-up", &extra, body, HOSTED_CHAT_REPLY).await;
    let payload = sent_json(result);
    assert_eq!(payload["max_completion_tokens"], 42_i64);
    assert!(payload.get("max_tokens").is_none());
    assert!(payload.get("allowed_openai_params").is_none());
}

#[rstest]
#[case::deployment_only("[]", None)]
#[case::allowlisted(r#"["user"]"#, Some("alice"))]
#[tokio::test]
async fn azure_o_series_filters_deployment_only_names(
    #[case] allowed: &str,
    #[case] expected: Option<&str>,
) {
    let extra = format!("      base_model: azure/o3-mini\n{AZURE_SETTINGS}");
    let body = format!(
        r#"{{"model":"routed","prompt":"hello","user":"alice","allowed_openai_params":{allowed}}}"#
    );
    let (result, _test) =
        text_exchange("stepped", "azure/o3-mini", &extra, &body, HOSTED_CHAT_REPLY).await;
    let payload = sent_json(result);
    assert_eq!(payload.get("user"), expected.map(JsonValue::from).as_ref());
    assert!(payload.get("allowed_openai_params").is_none());
}

#[rstest]
#[case::filtered_copy(r#","reasoning_effort":"none""#, Some("0.5"))]
#[case::consumed("", None)]
#[tokio::test]
async fn azure_restores_only_unconsumed_temperature(
    #[case] supplied: &str,
    #[case] expected: Option<&str>,
) {
    let extra = format!("      base_model: gpt-5\n{AZURE_SETTINGS}");
    let body = format!(
        r#"{{"model":"routed","prompt":"hello","temperature":0.5,"drop_params":true,"allowed_openai_params":["temperature"]{supplied}}}"#
    );
    let (result, _test) =
        text_exchange("stepped", "azure/chat-up", &extra, &body, HOSTED_CHAT_REPLY).await;
    let payload = sent_json(result);
    let temperature = expected.map(|value| serde_json::from_str::<JsonValue>(value).unwrap());
    assert_eq!(payload.get("temperature"), temperature.as_ref());
    assert!(payload.get("reasoning_effort").is_none());
    assert!(payload.get("allowed_openai_params").is_none());
}

#[rstest]
#[case::unsupported("", "", "2024-05-01-preview", None)]
#[case::supported("", "", "2024-06-01", Some("required"))]
#[case::deployment(
    "      api_version: '2024-06-01'\n",
    "",
    "2024-06-01",
    Some("required")
)]
#[case::null_uses_deployment(
    "      api_version: '2024-06-01'\n",
    r#","api_version":null"#,
    "2024-06-01",
    Some("required")
)]
#[case::caller_downgrade(
    "      api_version: '2024-06-01'\n",
    r#","api_version":"2024-04-01-preview""#,
    "2024-04-01-preview",
    None
)]
#[case::caller(
    "      api_version: '2024-05-01-preview'\n",
    r#","api_version":"2024-07-01""#,
    "2024-07-01",
    Some("required")
)]
#[tokio::test]
async fn azure_base_mapping_uses_resolved_version(
    #[case] deployment: &str,
    #[case] caller: &str,
    #[case] version: &str,
    #[case] expected: Option<&str>,
    #[values("bare", "stepped")] route: &str,
) {
    let global = if deployment.is_empty() {
        version
    } else {
        "2024-05-01-preview"
    };
    let extra = format!("{deployment}litellm_settings:\n  api_version: '{global}'\n");
    let body = format!(
        r#"{{
        "model":"routed","prompt":"hello","drop_params":true,
        "tools":[{{"type":"function","function":{{"name":"search"}}}}],
        "tool_choice":"required"{caller}
    }}"#
    );
    let (result, _test) =
        text_exchange(route, "azure/chat-up", &extra, &body, HOSTED_CHAT_REPLY).await;
    let line = &result.as_ref().unwrap().line;
    assert!(
        line.contains(&format!("/chat/completions?api-version={version} ")),
        "{line}"
    );
    let payload = sent_json(result);
    assert!(payload.get("api_version").is_none());
    assert_eq!(payload["tools"][0_usize]["function"]["name"], "search");
    assert_eq!(
        payload.get("tool_choice"),
        expected.map(JsonValue::from).as_ref()
    );
}

#[tokio::test]
async fn azure_schema_precedes_tools_and_explicit_choice() {
    let body = r#"{
        "model":"routed","prompt":"hello","tool_choice":"auto",
        "tools":[{"type":"function","function":{"name":"search"}}],
        "response_format":{"type":"json_schema","json_schema":{"name":"result","schema":{"type":"object"}}}
    }"#;
    let (result, _test) = text_exchange(
        "stepped",
        "azure/chat-up",
        AZURE_SETTINGS,
        body,
        HOSTED_CHAT_REPLY,
    )
    .await;
    let payload = sent_json(result);
    let tools = payload["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0_usize]["function"]["name"], "json_tool_call");
    assert_eq!(tools[1_usize]["function"]["name"], "search");
    assert_eq!(payload["tool_choice"], "auto");
    assert!(payload.get("response_format").is_none());
}

#[rstest]
#[case::bare("gpt-5.2-PRO")]
#[case::provider("gpt-5.6-SoL-2026-07-09")]
#[tokio::test]
async fn azure_mixed_case_effort_capabilities(#[case] base: &str) {
    let extra = format!("      base_model: {base}\n{AZURE_SETTINGS}");
    let body = r#"{"model":"routed","prompt":"hello","reasoning_effort":"xhigh","allowed_openai_params":[]}"#;
    let (result, _test) =
        text_exchange("stepped", "azure/chat-up", &extra, body, HOSTED_CHAT_REPLY).await;
    let payload = sent_json(result);
    assert_eq!(payload["reasoning_effort"], "xhigh");
    assert!(payload.get("base_model").is_none());
}

#[rstest]
#[case::deployment("", "2024-05-01-preview")]
#[case::caller(r#","api_version":"2024-07-01""#, "2024-07-01")]
#[tokio::test]
async fn foundry_text_api_version(
    #[case] caller: &str,
    #[case] version: &str,
    #[values("bare", "stepped")] route: &str,
) {
    let extra = "      api_version: '2024-05-01-preview'\n";
    let body = format!(r#"{{"model":"routed","prompt":"hello"{caller}}}"#);
    let (result, _test) = text_exchange(
        route,
        "azure_ai/mistral-large",
        extra,
        &body,
        HOSTED_CHAT_REPLY,
    )
    .await;
    let line = &result.as_ref().unwrap().line;
    assert!(
        line.starts_with(&format!("POST /v1/chat/completions?api-version={version} ")),
        "{line}"
    );
    assert!(sent_json(result).get("api_version").is_none());
}

#[rstest]
#[case::provider("azure/", "gpt-5-Adapter", "azure", false)]
#[case::bare("", "gpt-5-Adapter", "azure", false)]
#[case::exact("azure/", "gpt-5-adapter", "azure", true)]
#[case::bare_exact("", "gpt-5-adapter", "azure", true)]
#[case::unicode_alias("azure/", "gpt-5-\u{e9}TuDe", "azure", true)]
#[case::dated_provider("azure/", "gpt-5-adapter-2026-01-02", "azure", true)]
#[case::dated_bare("", "gpt-5-adapter-2026-01-02", "azure", true)]
#[case::fine_tune("azure/", "azure/ft:gpt-5-adapter:org:suffix:id", "azure", true)]
#[case::mixed_provider("", "gpt-5-Adapter", "openai", false)]
#[case::mismatched_prefix("azure/", "gpt-5-Adapter", "openai", false)]
#[tokio::test]
async fn azure_effort_catalog_order(
    #[case] prefix: &str,
    #[case] model: &str,
    #[case] provider: &str,
    #[case] enabled: bool,
) {
    let first = provider == "azure";
    let source = format!(
        r#"{{
            "{prefix}gpt-5-adapter":{{"litellm_provider":"azure","supports_xhigh_reasoning_effort":{first},
                "aliases":["azure/gpt-5-\u00c9tude"]}},
            "gpt-5-adapter-2026-01-02":{{"litellm_provider":"openai","supports_xhigh_reasoning_effort":false}},
            "azure/ft:gpt-5-adapter":{{"litellm_provider":"azure","supports_xhigh_reasoning_effort":true}},
            "{prefix}gpt-5-ADAPTER":{{"litellm_provider":"{provider}","supports_xhigh_reasoning_effort":{}}}
        }}"#,
        !first
    );
    let response = reply(
        "200 OK",
        &[("content-type", "application/json")],
        HOSTED_CHAT_REPLY,
    );
    let served = serve_http(response, Duration::ZERO).unwrap();
    let (app, state, _test) = routed_app("azure/chat-up", served.address, AZURE_SETTINGS).await;
    state.executor.model_cost.store(catalog_snapshot(&source));
    let body = format!(
        r#"{{"model":"routed","prompt":"hi","base_model":"{model}","reasoning_effort":"xhigh","drop_params":true}}"#
    );
    let payload = sent_json(exchange(app, posted("/v1/completions", &body), served).await);
    assert_eq!(
        payload.get("reasoning_effort"),
        enabled.then(|| JsonValue::from("xhigh")).as_ref()
    );
}

pub(super) fn catalog_snapshot(source: &str) -> Arc<CatalogSnapshot> {
    let snapshot = CatalogSnapshot::bundled(
        &mut BundledCatalog {
            asset: || Ok(source.as_bytes().to_vec()),
            cached: None,
        },
        CatalogProvenance::default(),
    );
    Arc::new(snapshot)
}

#[rstest]
#[case::canonical("azure/gpt-5-adapter", "azure/gpt-5-ADAPTER", "", "")]
#[case::aliases(
    "azure/a",
    "azure/b",
    r#","aliases":["azure/gpt-5-adapter"]"#,
    r#","aliases":["azure/gpt-5-ADAPTER"]"#
)]
#[tokio::test]
async fn azure_chat_adopts_reordered_catalog(
    #[case] first_key: &str,
    #[case] last_key: &str,
    #[case] first_alias: &str,
    #[case] last_alias: &str,
) {
    let first = format!(
        r#""{first_key}":{{"litellm_provider":"azure","supports_xhigh_reasoning_effort":true{first_alias}}}"#
    );
    let last = format!(
        r#""{last_key}":{{"litellm_provider":"azure","supports_xhigh_reasoning_effort":false{last_alias}}}"#
    );
    let response = reply(
        "200 OK",
        &[("content-type", "application/json")],
        HOSTED_CHAT_REPLY,
    );
    let served = serve_each(vec![response.clone(), response]).unwrap();
    let (app, state, _test) =
        routed_app("azure/gpt-5-Adapter", served.address, AZURE_SETTINGS).await;
    let body = r#"{"model":"routed","messages":[{"role":"user","content":"hi"}],"reasoning_effort":"xhigh","drop_params":true}"#;
    let path = "/v1/chat/completions";
    state
        .executor
        .model_cost
        .store(catalog_snapshot(&format!("{{{first},{last}}}")));
    assert_eq!(
        app.clone()
            .oneshot(posted(path, body))
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    state
        .executor
        .model_cost
        .store(catalog_snapshot(&format!("{{{last},{first}}}")));
    assert_eq!(
        app.oneshot(posted(path, body)).await.unwrap().status(),
        StatusCode::OK
    );
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || served.finish());
    let sent = tasks.join_next().await.unwrap().unwrap().unwrap();
    let [first_request, second_request] = sent.as_slice() else {
        panic!("the provider saw {} requests", sent.len());
    };
    let before: JsonValue = serde_json::from_str(&first_request.body).unwrap();
    let after: JsonValue = serde_json::from_str(&second_request.body).unwrap();
    assert!(before.get("reasoning_effort").is_none());
    assert_eq!(after["reasoning_effort"], "xhigh");
}

#[rstest]
#[case::single(r#"{"azure/gpt-5-adapter":{"litellm_provider":"azure","mode":"chat","supports_xhigh_reasoning_effort":true}}"#,true)]
#[case::reverse_order(r#"{
    "azure/gpt-5-adapter":{"litellm_provider":"azure","mode":"chat","supports_xhigh_reasoning_effort":true},
    "azure/gpt-5-ADAPTER":{"litellm_provider":"azure","mode":"chat","supports_xhigh_reasoning_effort":false}
}"#,false)]
#[case::forward_order(r#"{
    "azure/gpt-5-ADAPTER":{"litellm_provider":"azure","mode":"chat","supports_xhigh_reasoning_effort":false},
    "azure/gpt-5-adapter":{"litellm_provider":"azure","mode":"chat","supports_xhigh_reasoning_effort":true}
}"#,true)]
#[case::aliases(r#"{
    "azure/a":{"litellm_provider":"azure","mode":"chat","supports_xhigh_reasoning_effort":true,"aliases":["azure/gpt-5-adapter"]},
    "azure/b":{"litellm_provider":"azure","mode":"chat","supports_xhigh_reasoning_effort":false,"aliases":["azure/gpt-5-ADAPTER"]}
}"#,false)]
#[case::reversed_aliases(r#"{
    "azure/b":{"litellm_provider":"azure","mode":"chat","supports_xhigh_reasoning_effort":false,"aliases":["azure/gpt-5-ADAPTER"]},
    "azure/a":{"litellm_provider":"azure","mode":"chat","supports_xhigh_reasoning_effort":true,"aliases":["azure/gpt-5-adapter"]}
}"#,true)]
#[tokio::test]
async fn azure_chat_uses_the_startup_catalog(#[case] source: &str, #[case] enabled: bool) {
    let response = reply(
        "200 OK",
        &[("content-type", "application/json")],
        HOSTED_CHAT_REPLY,
    );
    let served = serve_http(response, Duration::ZERO).unwrap();
    let settings = config(&format!(
        "model_list:\n  - model_name: routed\n    litellm_params:\n      model: azure/gpt-5-Adapter\n      api_key: sk-test\n      api_base: http://{}/v1\n{AZURE_SETTINGS}",
        served.address
    ));
    let (executor, shared) = executor_and_shared(&settings, BTreeMap::new(), None);
    executor.model_cost.store(catalog_snapshot(source));
    let tasks = TaskTracker::new();
    let (app, _state) = application(&settings, executor, Arc::new(shared), &tasks)
        .await
        .unwrap();
    let body = r#"{"model":"routed","messages":[{"role":"user","content":"hi"}],"reasoning_effort":"xhigh","drop_params":true}"#;
    let sent = exchange(app, posted("/v1/chat/completions", body), served)
        .await
        .unwrap();
    assert!(sent.line.contains("/deployments/gpt-5-Adapter/"));
    let payload: JsonValue = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(
        payload.get("reasoning_effort"),
        enabled.then(|| JsonValue::from("xhigh")).as_ref()
    );
}
