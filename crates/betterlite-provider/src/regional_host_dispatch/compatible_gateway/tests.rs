#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::str::from_utf8;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::{Config, ProxyTrust};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use rstest::rstest;
use secrecy::SecretString;
use serde_json::Number;
use url::Url;

use crate::operation::{ChatOperation, OperationError, OperationRequest};
use crate::prepared::PreparedRequest;
use crate::prepared::deployment::Deployment;
use crate::provider::Provider;
use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;

use super::super::gateway::{Call, CompatibleCall, Regional};

fn config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("model_list: []\n")
    .expect("the config")
}

fn client() -> ProxiedClient {
    let policy =
        ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).expect("the policy");
    ProxiedClient::outbound(&Arc::new(policy)).expect("the client")
}

fn catalog() -> CatalogCapabilities {
    CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    }
}

fn runtime() -> Arc<RegionalRuntime> {
    Arc::new(
        RegionalRuntime::new(
            &config(),
            &client(),
            Arc::new(ModelCatalog::default()),
            LiveSecrets {
                lookup: Arc::new(SecretLookup::environment_only()),
                environment: Arc::default(),
            },
        )
        .expect("the runtime"),
    )
}

fn entry(model: &str, api_base: &str) -> Deployment {
    Deployment {
        model: String::from(model),
        api_base: String::from(api_base),
        endpoint: Url::parse("https://host/v1/chat/completions").expect("the endpoint"),
        api_key: Some(SecretString::from("route-key")),
        authorization: None,
        organization: None,
        timeout: Duration::from_secs(30),
        max_retries: None,
        drop_params: None,
        additional_drop_params: Vec::new(),
        global_drop_params: false,
        provider_affinity_header: None,
        anthropic: None,
        regional: Some(runtime()),
        self_hosted: None,
        subscription: None,
        model_id: Some(String::from("dep-compatible")),
    }
}

fn request(body: &'static [u8]) -> OperationRequest {
    OperationRequest::Chat(Box::new(ChatOperation {
        model: String::from("up"),
        request: ChatRequest::parse(body).expect("a chat request"),
        control: ControlOptions::default(),
    }))
}

const PLAIN: &[u8] =
    br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"max_completion_tokens":7}"#;
const PARTS: &[u8] = br#"{"model":"g","messages":[{"role":"user","content":[{"type":"text","text":"part one"},{"type":"text","text":"part two"}]}]}"#;
const CUSTOM: &[u8] = br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"max_completion_tokens":7,"route_marker":"kept"}"#;
const REASONING: &[u8] =
    br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"reasoning_effort":"low"}"#;
const REASONING_COSTS: &str = r#"{
    "tencent/deepseek-v3": {"litellm_provider": "tencent", "mode": "chat", "supports_reasoning": true},
    "tencent/minimax-m3": {"litellm_provider": "tencent", "mode": "chat", "supports_reasoning": true, "supports_adaptive_thinking": true}
}"#;

// Every compatible arm posts the provider's own chat body to get_llm_provider's base with the deployment's bearer.
#[rstest]
#[case::dashscope((
    Regional::Dashscope,
    "qwen-plus",
    "https://host",
    PLAIN,
    "https://host/chat/completions",
    "\"max_completion_tokens\":7"
))]
#[case::qwencloud((
    Regional::Qwencloud,
    "qwen-plus",
    "https://host",
    PLAIN,
    "https://host/chat/completions",
    "\"max_completion_tokens\":7"
))]
#[case::qwen_ai_platform((
    Regional::QwenAiPlatform,
    "qwen-plus",
    "https://host",
    PLAIN,
    "https://host/chat/completions",
    "\"max_completion_tokens\":7"
))]
#[case::ai21_chat((
    Regional::Ai21Chat,
    "jamba-large",
    "https://host/",
    PLAIN,
    "https://host/chat/completions",
    "\"max_tokens\":7"
))]
#[case::modelscope((
    Regional::Modelscope,
    "Qwen/Qwen3",
    "https://host",
    PARTS,
    "https://host/chat/completions",
    "\"content\":\"part onepart two\""
))]
#[case::tencent((
    Regional::Tencent,
    "deepseek-v3",
    "https://host",
    PLAIN,
    "https://host/v1/chat/completions",
    "\"max_completion_tokens\":7"
))]
#[case::volcengine((
    Regional::Volcengine,
    "doubao-1.5",
    "https://host",
    PLAIN,
    "https://host/chat/completions",
    "\"max_tokens\":7"
))]
fn compatible_slugs(
    #[case] slug: (
        Regional,
        &'static str,
        &'static str,
        &'static [u8],
        &'static str,
        &'static str,
    ),
) {
    let (regional, model, api_base, body, url, marker) = slug;
    let entry = entry(model, api_base);
    let prepared = Provider::Regional(regional)
        .prepare(&request(body), &entry, &catalog())
        .expect("the prepared compatible call");
    let call = compatible_call(&prepared);
    assert_eq!(call.chat.http.url.as_str(), url);
    assert_eq!(
        call.chat
            .http
            .headers
            .get("authorization")
            .and_then(|value| value.to_str().ok()),
        Some("Bearer route-key")
    );
    let sent = String::from_utf8(call.chat.http.body.clone()).expect("the body text");
    assert!(sent.contains(marker), "{sent}");
    assert_eq!(call.model, model);
}

// The runtime the deployment carries, over a cost map the test picks.
fn reasoning_runtime(costs: &str) -> Arc<RegionalRuntime> {
    let catalog =
        ModelCatalog::parse(costs.as_bytes(), UnknownFields::Reject).expect("the model cost map");
    Arc::new(
        RegionalRuntime::new(
            &config(),
            &client(),
            Arc::new(catalog),
            LiveSecrets {
                lookup: Arc::new(SecretLookup::environment_only()),
                environment: Arc::default(),
            },
        )
        .expect("the runtime"),
    )
}

fn with_runtime(mut entry: Deployment, runtime: Arc<RegionalRuntime>) -> Deployment {
    entry.regional = Some(runtime);
    entry
}

fn compatible_call(prepared: &PreparedRequest) -> &CompatibleCall {
    let PreparedRequest::Regional(regional) = prepared else {
        panic!("a regional prepared request");
    };
    let Call::Compatible(call) = &regional.call else {
        panic!("a compatible call");
    };
    call
}

#[test]
fn compatible_calls_accept_json() {
    let deployment = entry("qwen-plus", "https://host");
    let prepared = Provider::Regional(Regional::Dashscope)
        .prepare(&request(PLAIN), &deployment, &catalog())
        .unwrap();
    let headers = &compatible_call(&prepared).chat.http.headers;
    assert_eq!(headers.get("accept").unwrap(), "application/json");
}

#[test]
fn volcengine_auto_thinking_reaches_the_body() {
    let input = br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"thinking":{"type":"auto"},"max_completion_tokens":96}"#;
    let deployment = entry("doubao-1.5", "https://host");
    let prepared = Provider::Regional(Regional::Volcengine)
        .prepare(&request(input), &deployment, &catalog())
        .unwrap();
    let body: Object = serde_json::from_slice(&compatible_call(&prepared).chat.http.body).unwrap();
    assert_eq!(
        body["thinking"],
        serde_json::from_str::<Json>(r#"{"type":"auto"}"#).unwrap()
    );
    assert_eq!(body["max_tokens"], Json::Number(Number::from(96_u8)));
    assert!(!body.contains_key("max_completion_tokens"));
    assert!(!body.contains_key("extra_body"));
}

// add_provider_specific_params_to_optional_params: an unknown caller name travels under extra_body and is lifted before the post.
#[test]
fn a_provider_parameter_reaches_the_body_top_level() {
    let entry = entry("doubao-1.5", "https://host");
    let prepared = Provider::Regional(Regional::Volcengine)
        .prepare(&request(CUSTOM), &entry, &catalog())
        .expect("the prepared call");
    let sent = from_utf8(&compatible_call(&prepared).chat.http.body).unwrap();
    assert!(sent.contains("\"route_marker\":\"kept\""), "{sent}");
    assert!(!sent.contains("extra_body"), "{sent}");
}

// litellm.supports_reasoning: the cost map's flag adds the reasoning names and maps the effort into extra_body.thinking.
#[test]
fn a_reasoning_tencent_model_maps_the_effort_into_thinking() {
    let entry = with_runtime(
        entry("deepseek-v3", "https://host"),
        reasoning_runtime(REASONING_COSTS),
    );
    let prepared = Provider::Regional(Regional::Tencent)
        .prepare(&request(REASONING), &entry, &catalog())
        .expect("the prepared call");
    let sent = from_utf8(&compatible_call(&prepared).chat.http.body).unwrap();
    assert!(
        sent.contains("\"thinking\":{\"type\":\"enabled\"}"),
        "{sent}"
    );
}

fn tencent_thinking_body(model: &str) -> Object {
    let input = br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"thinking":{"type":"enabled","budget_tokens":128},"reasoning_effort":"none"}"#;
    let deployment = with_runtime(
        entry(model, "https://host"),
        reasoning_runtime(REASONING_COSTS),
    );
    let prepared = Provider::Regional(Regional::Tencent)
        .prepare(&request(input), &deployment, &catalog())
        .unwrap();
    serde_json::from_slice(&compatible_call(&prepared).chat.http.body).unwrap()
}

#[test]
fn tencent_adaptive_model_sends_enabled_thinking_as_adaptive() {
    let body = tencent_thinking_body("minimax-m3");
    let expected =
        serde_json::from_str::<Json>(r#"{"type":"adaptive","budget_tokens":128}"#).unwrap();
    assert_eq!(body["thinking"], expected);
    assert!(!body.contains_key("reasoning_effort"));
    assert!(!body.contains_key("extra_body"));
}

#[test]
fn tencent_adaptive_flag_absent_keeps_enabled() {
    let body = tencent_thinking_body("deepseek-v3");
    let expected =
        serde_json::from_str::<Json>(r#"{"type":"enabled","budget_tokens":128}"#).unwrap();
    assert_eq!(body["thinking"], expected);
    assert!(!body.contains_key("reasoning_effort"));
    assert!(!body.contains_key("extra_body"));
}

// Without the cost map's flag the effort is not one of the model's names, and the mapping answers 400.
#[test]
fn a_tencent_model_without_reasoning_refuses_the_effort() {
    let entry = entry("deepseek-v3", "https://host");
    let error = Provider::Regional(Regional::Tencent)
        .prepare(&request(REASONING), &entry, &catalog())
        .expect_err("the unsupported parameter");
    assert!(
        matches!(error, OperationError::Parameters { .. }),
        "{error:?}"
    );
}
