#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant as WallInstant};

use super::ports::{Deadline, Runtime};
use super::{CompletionError, SdkSuggestModel, SuggestModelRequest, arguments};
use crate::policy_catalog_routes::PolicySuggestModel as _;
use crate::policy_catalog_routes::tests::{client as proxied_client, environment, start};
use axum::Router;
use axum::http::header;
use axum::routing::post;
use betterlite_config::{proxy::ProxyPolicy, types::ProxyTrust};
use betterlite_core::api::chat_agentic_loop::{
    ChatLoopResult, LoggingHandle, fake_stream::FakeStreamPort as _,
};
use betterlite_core::operation::chat::{ChatCall as _, ChatCallInput, ChatFailure};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::decisions::Json;
use betterlite_models::params::{ChatParameters, ParameterPolicy};
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use betterlite_openai::chat::ChatRequest;
use betterlite_policy::policy_suggester::{DEFAULT_MODEL, SUGGEST_TEMPERATURE, suggest_tool};
use betterlite_provider::provider::Provider;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::ports::{IdSource as _, WrapperClock as _};
use betterlite_sdk::completion_call::ports::{ModelFacts as _, Sleeper as _};
use betterlite_sdk::completion_request::args::JsonObject;
use betterlite_sdk::completion_request::call::PreparedTimeout;
use betterlite_sdk::completion_request::ports::{
    CompletionTimeout as _, ModelMetadata as _, ParameterMappingRequest, PromptManagement as _,
    PromptRequest, ProviderLookup, TimeoutRequest,
};
use chrono::Local;
use rstest::rstest;
use serde_json::value::RawValue;
use tokio::time::Instant;
use uuid::Uuid;

fn model() -> SdkSuggestModel {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    SdkSuggestModel::new(client, BTreeMap::new(), &Arc::new(CatalogStore::bundled()))
}

fn retained_models() -> SdkSuggestModel {
    let data = br#"{
        "my-chat":{"litellm_provider":"openai"},
        "my-text":{"litellm_provider":"text-completion-openai"},
        "my-org/my-chat":{"litellm_provider":"openai"},
        "groq/my-chat":{"litellm_provider":"openai"}
    }"#;
    let catalog = ModelCatalog::parse(data, UnknownFields::Reject).unwrap();
    let store = Arc::new(CatalogStore::default());
    let client = SdkSuggestModel::new(proxied_client(), BTreeMap::new(), &store);
    store.store(Arc::new(CatalogSnapshot::from(Arc::new(catalog))));
    let info = client.model_info("my-chat", "openai").unwrap();
    assert_eq!(info["model"], "my-chat");
    store.store(Arc::default());
    assert!(client.model_info("my-chat", "openai").is_none());
    client
}

#[test]
fn deployment_prefers_the_groq_prefix_to_retained_chat_membership() {
    let client = retained_models();
    let deployment = client.deployment("groq/my-chat").unwrap();
    assert_eq!(Provider::slug(&deployment), "groq");
    assert_eq!(deployment.api_base, "https://api.groq.com/openai/v1");
    assert_eq!(deployment.model_id, "my-chat");
}

#[test]
fn supported_params_prefers_the_groq_prefix_to_retained_chat_membership() {
    let client = retained_models();
    let model = "groq/my-chat";
    let openai = client.supported_params(model, Some("openai")).unwrap();
    assert!(openai.iter().any(|name| name == "user"));
    assert!(openai.iter().any(|name| name == "max_retries"));
    let groq = client.supported_params(model, Some("groq")).unwrap();
    assert!(groq.iter().any(|name| name == "tools"));
    assert!(!groq.iter().any(|name| name == "max_retries"));
    let inferred = client.supported_params(model, None).unwrap();
    assert_eq!(inferred, groq);
    assert_ne!(inferred, openai);
}

#[test]
fn groq_parameter_lookup_follows_a_swapped_cost_map() {
    let store = Arc::new(CatalogStore::default());
    let client = SdkSuggestModel::new(proxied_client(), BTreeMap::new(), &store);
    let params = || client.supported_params("groq/my-chat", None).unwrap();
    let initial = params();
    assert!(!initial.iter().any(|name| name == "reasoning_effort"));
    assert!(!initial.iter().any(|name| name == "web_search_options"));
    let data = br#"{"groq/my-chat":{
        "litellm_provider":"groq",
        "supports_reasoning":true,
        "supports_web_search":true
    }}"#;
    let catalog = ModelCatalog::parse(data, UnknownFields::Reject).unwrap();
    store.store(Arc::new(CatalogSnapshot::from(Arc::new(catalog))));
    let updated = params();
    assert!(updated.iter().any(|name| name == "reasoning_effort"));
    assert!(updated.iter().any(|name| name == "web_search_options"));
    store.store(Arc::default());
    assert_eq!(params(), initial);
}

#[rstest]
#[case::chat("my-chat", None, None, "openai")]
#[case::text("my-text", None, None, "text-completion-openai")]
#[case::explicit("my-chat", Some("groq"), None, "groq")]
#[case::prefixed("groq/my-chat", None, None, "groq")]
#[case::unregistered_base("my-chat", None, Some("https://example.test/v1"), "openai")]
#[case::namespaced("my-org/my-chat", None, None, "openai")]
#[case::endpoint("my-chat", None, Some("https://api.groq.com/openai/v1"), "groq")]
fn suggestions_resolve_retained_models(
    #[case] name: &str,
    #[case] provider: Option<&str>,
    #[case] api_base: Option<&str>,
    #[case] expected: &str,
) {
    let client = retained_models();
    let resolved = client
        .resolve_provider(&ProviderLookup {
            model: name,
            custom_llm_provider: provider,
            api_base,
            api_key: None,
        })
        .unwrap();
    assert_eq!(resolved.provider.slug(), expected);
    let chat = client.deployment("my-chat").unwrap();
    assert_eq!(chat.model_id, "my-chat");
}

#[test]
fn sdk_model_drop_policy() {
    let client = model();
    let request = SuggestModelRequest {
        model: DEFAULT_MODEL.to_owned(),
        system_prompt: String::new(),
        user_prompt: String::new(),
        tool: suggest_tool(),
        temperature: SUGGEST_TEMPERATURE,
    };
    let args = arguments(&request).unwrap();
    assert_eq!(args["drop_params"], Json::Bool(true));
    assert_eq!(args["stream"], Json::Bool(false));
    let parameters: ChatParameters =
        serde_json::from_str(r#"{"model":"unused","tools":[],"temperature":0.2}"#).unwrap();
    let mapping = client
        .parameter_mapping(&ParameterMappingRequest {
            model: "gpt-5-search-api",
            custom_llm_provider: "openai",
            base_model: None,
            parameters: &parameters,
            policy: &ParameterPolicy {
                drop_params: true,
                additional_drop_params: Vec::new(),
                allowed_openai_params: Vec::new(),
            },
        })
        .unwrap();
    assert_eq!(mapping.dropped_fields, ["temperature", "tools"]);
    assert!(mapping.provider_fields.is_empty());
    let info = client.model_info(DEFAULT_MODEL, "openai").unwrap();
    assert_eq!(info["model"], DEFAULT_MODEL);
    assert!(client.model_info("unlisted", "openai").is_none());
    let policy = client.chat_policy(DEFAULT_MODEL, "openai", None);
    assert!(policy.mapper.is_none());
    assert!(!policy.translates_developer_role);
}

#[tokio::test(start_paused = true)]
async fn sdk_runtime() {
    let runtime = Runtime {
        start: WallInstant::now()
            .checked_sub(Duration::from_secs(1))
            .unwrap(),
    };
    assert_ne!(runtime.next_call_id(), runtime.next_call_id());
    Uuid::parse_str(&runtime.next_call_id()).unwrap();
    assert!(runtime.monotonic() >= Duration::from_secs(1));
    let before = Local::now();
    assert!(runtime.now() >= before);
    let start = Instant::now();
    runtime.sleep(Duration::from_secs(1)).await;
    assert_eq!(start.elapsed(), Duration::from_secs(1));
    let deadline = Deadline(Duration::from_mins(100));
    let timeout = deadline
        .resolve(&TimeoutRequest {
            model_timeout: None,
            timeout: None,
            request_timeout: None,
            configured_request_timeout: None,
            custom_llm_provider: "openai",
        })
        .unwrap();
    assert_eq!(timeout, PreparedTimeout::Seconds(6000.0));
    let raw = RawValue::from_string(String::from("{}")).unwrap();
    let response =
        runtime.wrap_model_response(raw, DEFAULT_MODEL, "openai", &LoggingHandle::Absent);
    assert!(matches!(response,ChatLoopResult::Response(body) if body.get()=="{}"));
}

fn prompt() -> PromptRequest {
    PromptRequest {
        model: DEFAULT_MODEL.to_owned(),
        messages: Vec::new(),
        non_default_params: JsonObject::new(),
        prompt_id: None,
        prompt_variables: None,
        prompt_label: None,
        prompt_version: None,
    }
}

#[tokio::test]
async fn sdk_direct_prompts() {
    let client = model();
    let runtime = &client.runtime;
    assert!(!runtime.should_run(None, &JsonObject::new(), None));
    assert_eq!(
        runtime
            .get_chat_completion_prompt(prompt())
            .await
            .unwrap()
            .model,
        DEFAULT_MODEL
    );
    assert_eq!(
        runtime
            .async_completion_prompt(prompt())
            .await
            .unwrap()
            .model,
        DEFAULT_MODEL
    );
}

#[tokio::test]
async fn sdk_rejects_streaming() {
    let client = model();
    let request: ChatRequest = serde_json::from_str(r#"{"stream":true,"messages":[]}"#).unwrap();
    assert!(matches!(
        client.chat.prepare(&request),
        Err(ChatFailure::Mismatched)
    ));
    let input = ChatCallInput {
        deployment: client.deployment(DEFAULT_MODEL).unwrap(),
        request: &request,
        logging: None,
    };
    assert!(matches!(
        client.chat.stream(input, ControlOptions::default()).await,
        Err(ChatFailure::Mismatched)
    ));
}

const JUDGE_ANSWER: &str = r#"{"id":"chatcmpl-judge","object":"chat.completion","created":1,"model":"gpt-suggest-upstream","choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"judged"}}]}"#;

fn json(text: &str) -> Json {
    serde_json::from_str(text).unwrap()
}

#[tokio::test]
async fn sdk_acompletion_sends_the_given_arguments() {
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let recorded = Arc::clone(&seen);
    let handler = move |body: String| async move {
        recorded.lock().unwrap().push(body);
        ([(header::CONTENT_TYPE, "application/json")], JUDGE_ANSWER)
    };
    let app = Router::new().route("/chat/completions", post(handler));
    let (url, mut server) = start(app).await;
    let suggester = SdkSuggestModel::new(
        proxied_client(),
        environment(url),
        &Arc::new(CatalogStore::bundled()),
    );
    let arguments: RequestMap = serde_json::from_str(
        r#"{"model":"openai/gpt-suggest-upstream","messages":[{"role":"user","content":"judge this"}],"num_retries":0,"drop_params":true,"temperature":0.2}"#,
    )
    .unwrap();
    let outcome = Box::pin(suggester.acompletion(arguments)).await.unwrap();
    server.shutdown().await;
    let CallOutcome::Response(Json::Object(answer)) = outcome else {
        panic!("the call answered no completion object");
    };
    assert_eq!(
        answer.get("id"),
        Some(&Json::Text(String::from("chatcmpl-judge")))
    );
    let bodies = seen.lock().unwrap().clone();
    assert_eq!(bodies.len(), 1);
    let sent: RequestMap = serde_json::from_str(&bodies[0]).unwrap();
    assert_eq!(
        sent.get("model"),
        Some(&Json::Text(String::from("gpt-suggest-upstream")))
    );
    assert_eq!(
        sent.get("messages"),
        Some(&json(r#"[{"role":"user","content":"judge this"}]"#))
    );
    assert_eq!(sent.get("temperature"), Some(&json("0.2")));
    assert!(!sent.contains_key("tools"));
    assert!(!sent.contains_key("drop_params"));
}

#[rstest]
#[case::absent(r#"{"messages":[{"role":"user","content":"hi"}]}"#)]
#[case::null(r#"{"model":null,"messages":[{"role":"user","content":"hi"}]}"#)]
#[case::number(r#"{"model":7,"messages":[{"role":"user","content":"hi"}]}"#)]
#[tokio::test]
async fn sdk_acompletion_refuses_arguments_without_a_text_model(#[case] text: &'static str) {
    let arguments: RequestMap = serde_json::from_str(text).unwrap();
    let refused = Box::pin(model().acompletion(arguments)).await;
    assert!(matches!(refused, Err(CompletionError::MissingModel)));
}
