#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo, ProxyTrust};
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::{ChatDeployment, OpenAiDefaults};
use betterlite_openai::chat::provider_error::ErrorBodyKind;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_secret_managers::secret_lookup::{SecretLookup, live::LiveSecrets};
use http::{HeaderMap, HeaderValue};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::Mutex as AsyncMutex;

use super::media_providers::MediaProviders;
use super::speech_providers::SpeechProviders;
use super::subscription::Subscription;
use crate::anthropic_dispatch::Anthropic;
use crate::anthropic_dispatch::base::Surface;
use crate::azure_dispatch::call::Composition;
use crate::bedrock_dispatch_contract::Bedrock;
use crate::legacy_dispatch::Legacy;
use crate::legacy_dispatch::settings::{LegacyInputs, LegacySettings};
use crate::openai_dispatch::OpenAi;
use crate::operation::{
    ChatCompletion, ChatOperation, OperationError, OperationRequest, OperationResult,
};
use crate::prepared::PreparedRequest;
use crate::prepared::Upstream;
use crate::prepared::deployment::Deployment;
use crate::provider::Provider;
use crate::studio_dispatch::Gemini;
use crate::vertex_dispatch::VertexAi;
use crate::xai_mistral::XaiMistral;

fn listed(model: &str, api_base: &str) -> ChatDeployment {
    ChatDeployment::resolve(
        &ModelDeployment {
            model_name: String::from("g"),
            litellm_params: LiteLlmParams {
                ssl_verify: None,
                model: Some(model.to_owned()),
                api_base: Some(api_base.to_owned()),
                api_key: Some(SecretString::from("configured-key")),
                api_version: None,
                timeout: None,
                stream_timeout: None,
                max_retries: None,
                rpm: None,
                tpm: None,
                weight: None,
            },
            model_info: ModelInfo::default(),
        },
        &OpenAiDefaults::default(),
    )
    .expect("deployment")
}

fn deployment() -> Deployment {
    Deployment::from_chat(&listed("openai/up", "http://127.0.0.1:9/v1"))
}

fn catalog() -> CatalogCapabilities {
    CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    }
}

// the composition a caller builds once and hands to every provider construction
fn azure_composition() -> Arc<Composition> {
    Arc::new(Composition::default())
}

fn chat() -> OperationRequest {
    OperationRequest::Chat(Box::new(ChatOperation {
        model: String::from("up"),
        request: ChatRequest::parse(br#"{"model":"g","messages":[]}"#).expect("request"),
        control: ControlOptions::default(),
    }))
}

fn client() -> ProxiedClient {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).expect("policy");
    ProxiedClient::outbound(&Arc::new(policy)).expect("client")
}

#[rstest]
#[case::anthropic_text(
    Provider::Anthropic(Anthropic {
        surface: Surface::Legacy
    }),
    "anthropic"
)]
#[case::bedrock(Provider::Bedrock(Bedrock), "bedrock")]
#[case::vertex_ai(Provider::VertexAi(VertexAi), "vertex_ai")]
#[case::gemini(Provider::Gemini(Gemini), "gemini")]
#[case::xai_mistral(Provider::XaiMistral(XaiMistral), "xai_mistral")]
#[case::subscription(Provider::Subscription(Subscription::Chatgpt), "subscription")]
#[case::media(Provider::MediaProviders(MediaProviders::Recraft), "media_providers")]
#[case::speech(Provider::SpeechProviders(SpeechProviders), "speech_providers")]
#[tokio::test]
async fn provider_framework_tests_behavior(#[case] provider: Provider, #[case] name: &str) {
    let request = chat();
    let deployment = deployment();
    let refused = provider
        .prepare(&request, &deployment, &catalog())
        .expect_err("a stub provider never prepares a request");
    assert_eq!(
        refused.to_string(),
        format!("betterlite has no executable adapter for the {name} provider")
    );

    let prepared = Provider::OpenAi(OpenAi)
        .prepare(&request, &deployment, &catalog())
        .expect("the openai adapter prepares chat");
    let client = client();
    let sent = match provider.execute(&client, &prepared, &deployment).await {
        Ok(_answer) => panic!("a stub provider never sends a request"),
        Err(error) => error,
    };
    assert_eq!(
        sent.to_string(),
        format!("betterlite has no executable adapter for the {name} provider")
    );

    let upstream = Upstream::Buffered(UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: b"{}".to_vec(),
    });
    let decoded = match provider.decode(&prepared, upstream) {
        Ok(_answer) => panic!("a stub provider never decodes an answer"),
        Err(error) => error,
    };
    assert!(matches!(decoded, OperationError::UnavailableAdapter { .. }));
}

// The compatible family answers its slugs and runs chat through the shared OpenAI execution.
#[test]
fn the_compatible_family_prepares_and_decodes_chat() {
    let provider =
        Provider::from_slug("empower", &azure_composition()).expect("the compatible slug resolves");
    let prepared = provider
        .prepare(&chat(), &deployment(), &catalog())
        .expect("the compatible adapter prepares chat");
    assert!(matches!(&prepared, PreparedRequest::Compatible(_)));
    let upstream = Upstream::Buffered(UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: br#"{"id":"chatcmpl-1","object":"chat.completion","created":1,"model":"up","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}]}"#.to_vec(),
    });
    assert!(matches!(
        provider
            .decode(&prepared, upstream)
            .expect("the reply decodes"),
        OperationResult::Chat(_)
    ));
}

#[rstest]
#[case::litellm_proxy("litellm_proxy", Legacy::LitellmProxy)]
#[case::aleph_alpha("aleph_alpha", Legacy::AlephAlpha)]
#[case::custom("custom", Legacy::Custom)]
fn legacy_slugs_select_a_legacy_provider(#[case] slug: &str, #[case] legacy: Legacy) {
    let composition = azure_composition();
    assert_eq!(
        Provider::from_slug(slug, &composition).unwrap(),
        Provider::Legacy(legacy)
    );
    assert_eq!(
        Provider::from_slug(slug, &composition).unwrap().name(),
        "legacy"
    );
}

#[test]
fn a_slug_no_family_answers_stays_unavailable() {
    let composition = azure_composition();
    let Err(OperationError::UnavailableAdapter { provider }) =
        Provider::from_slug("not_a_provider", &composition)
    else {
        panic!("a slug no family answers has no adapter");
    };
    assert_eq!(provider, "not_a_provider");
}

// Both Azure slugs build the Azure adapter, which carries the one composition the caller injected.
#[rstest]
#[case::azure("azure")]
#[case::azure_text("azure_text")]
fn the_azure_slugs_build_the_azure_adapter(#[case] slug: &str) {
    let composition = Arc::new(Composition::from_environment(BTreeMap::from([(
        String::from("AZURE_API_KEY"),
        String::from("injected-key"),
    )])));
    let provider = Provider::from_slug(slug, &composition).expect("the azure slug resolves");
    let Provider::Azure(adapter) = &provider else {
        panic!("the azure slug builds the azure adapter");
    };
    let carried = adapter
        .composition
        .0
        .secret("AZURE_API_KEY")
        .expect("the injected key travels with the adapter");
    assert_eq!(carried.expose_secret(), "injected-key");
    assert_eq!(provider.name(), "azure");
}

#[test]
fn a_proxy_deployment_keeps_the_nested_model_without_the_proxy_prefix() {
    let chat = listed(
        "litellm_proxy/gemini/gemini-1.5-pro",
        "https://proxy.example",
    );
    assert_eq!(
        Provider::from_deployment(&chat, &azure_composition()).unwrap(),
        Provider::Legacy(Legacy::LitellmProxy)
    );
    assert_eq!(Deployment::from_chat(&chat).model, "gemini/gemini-1.5-pro");
}

#[test]
fn a_custom_deployment_strips_its_prefix() {
    let chat = listed("custom/my-model", "https://custom.example/generate");
    assert_eq!(
        Provider::from_deployment(&chat, &azure_composition()).unwrap(),
        Provider::Legacy(Legacy::Custom)
    );
    assert_eq!(Deployment::from_chat(&chat).model, "my-model");
}

// get_error_class makes the native xAI and Mistral error from text and status, so only those slugs drop the provider body
#[rstest]
#[case::xai("xai/grok-4", true)]
#[case::mistral("mistral/mistral-large", true)]
#[case::codestral("codestral/codestral-latest", true)]
#[case::openai("openai/gpt-4o", false)]
#[case::anthropic("anthropic/claude", false)]
fn native_bindings_build_message_only_errors(#[case] model: &str, #[case] message_only: bool) {
    let deployment = listed(model, "http://127.0.0.1:9/v1");
    let kind = Provider::error_body(&deployment);
    assert_eq!(matches!(kind, ErrorBodyKind::MessageOnly), message_only);
}

mod credentials;
mod foreign_operation;
mod openai;
mod resolution;
mod system_messages_first;

#[rstest]
#[case::fal("fal_ai", MediaProviders::Fal)]
#[case::bfl("black_forest_labs", MediaProviders::Forest)]
#[case::runway("runwayml", MediaProviders::Runway)]
#[case::recraft("recraft", MediaProviders::Recraft)]
#[case::topaz("topaz", MediaProviders::Topaz)]
fn media_provider_slugs(#[case] slug: &str, #[case] adapter: MediaProviders) {
    assert_eq!(
        Provider::from_slug(slug, &azure_composition()).unwrap(),
        Provider::MediaProviders(adapter)
    );
}

#[test]
fn fal_stream_before_validation() {
    let OperationRequest::Chat(call) = chat() else {
        panic!("expected chat")
    };
    let mut target = deployment();
    target.api_key = None;
    let Err(OperationError::Provider { response }) = Provider::MediaProviders(MediaProviders::Fal)
        .prepare(&OperationRequest::Stream(call), &target, &catalog())
    else {
        panic!("expected stream rejection")
    };
    assert_eq!(response.status, 400);
    assert_eq!(
        response.body,
        b"fal_ai chat completions do not support streaming"
    );
}

fn prepared_vision(provider: &Provider) -> PreparedRequest {
    let mut target = deployment();
    target.api_base = "https://test.example/api/".to_owned();
    let OperationRequest::Chat(mut call) = chat() else {
        panic!("expected chat")
    };
    call.request=ChatRequest::parse(br#"{"model":"vision","temperature":0.5,"headers":{"x-test":"ok","authorization":"Bearer caller"},"messages":[{"role":"user","content":[{"type":"text","text":"read"},{"type":"image_url","image_url":{"url":"https://test.example/file"}}]}]}"#).unwrap();
    provider
        .prepare(&OperationRequest::Chat(call), &target, &catalog())
        .unwrap()
}

#[test]
fn fal_vision_dispatch() {
    let provider = Provider::MediaProviders(MediaProviders::Fal);
    let prepared = prepared_vision(&provider);
    let PreparedRequest::Fal(plan) = &prepared else {
        panic!("expected Fal")
    };
    let http = &plan.chat.http;
    assert_eq!(http.url.as_str(), "https://test.example/api/up");
    assert_eq!(
        http.headers.get("authorization").unwrap(),
        "Key configured-key"
    );
    assert_eq!(http.headers.get("x-test").unwrap(), "ok");
    assert_eq!(http.headers.get_all("authorization").iter().count(), 1);
    assert_eq!(
        http.body,
        br#"{"prompt":"read","image_url":"https://test.example/file","temperature":0.5}"#
    );
    let upstream=Upstream::Buffered(UpstreamResponse{status:200,headers:HeaderMap::new(),body:br#"{"output":"result","reasoning":"why","usage_info":{"input_tokens":2,"output_tokens":5}}"#.to_vec()});
    let OperationResult::Chat(ChatCompletion::OpenAi(reply)) =
        provider.decode(&prepared, upstream).unwrap()
    else {
        panic!("expected chat")
    };
    assert_eq!(reply.model, "vision");
    assert_eq!(reply.usage.total_tokens, 7);
    let choice = reply.choices.first().unwrap();
    assert_eq!(choice.message.content.as_deref(), Some("result"));
    assert_eq!(choice.message.reasoning_content.as_deref(), Some("why"));
    assert_eq!(choice.finish_reason.as_deref(), Some("stop"));
}

#[test]
fn malformed_fal_reply() {
    let provider = Provider::MediaProviders(MediaProviders::Fal);
    let prepared = prepared_vision(&provider);
    let mut headers = HeaderMap::new();
    headers.insert("x-request-id", HeaderValue::from_static("fal-bad-reply"));
    headers.append("x-info", HeaderValue::from_static("a"));
    headers.append("x-info", HeaderValue::from_static("b"));
    let malformed = Upstream::Buffered(UpstreamResponse {
        status: 200,
        headers,
        body: b"{}".to_vec(),
    });
    let Err(OperationError::Provider { response }) = provider.decode(&prepared, malformed) else {
        panic!("expected Fal reply error")
    };
    assert_eq!(response.status, 422);
    assert_eq!(
        response.headers.get("x-request-id").unwrap(),
        "fal-bad-reply"
    );
    assert_eq!(response.headers.get("x-info").unwrap(), "a, b");
}

#[rstest]
#[case::configured(MediaProviders::Fal, true, "configured-key")]
#[case::global(MediaProviders::Fal, false, "global")]
#[case::unrelated(MediaProviders::Runway, false, "configured-key")]
#[tokio::test]
async fn fal_credentials(
    #[case] adapter: MediaProviders,
    #[case] configured: bool,
    #[case] expected: &str,
) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("model_list: []\nlitellm_settings:\n  api_key: global\n  headers: {x-test: local}\n")
    .unwrap();
    let mut target = deployment();
    target.legacy = Some(LegacyInputs {
        settings: Arc::new(LegacySettings::from_config(&config, false)),
        base_configured: configured,
        key_configured: configured,
    });
    let provider = Provider::MediaProviders(adapter);
    provider.credentials(&chat(), &mut target).await.unwrap();
    assert_eq!(target.api_key.as_ref().unwrap().expose_secret(), expected);
    assert_eq!(target.api_base.is_empty(), expected == "global");
}

#[test]
fn fal_chat_stream_flag() {
    let OperationRequest::Chat(mut call) = chat() else {
        panic!("expected chat")
    };
    call.request.stream = true;
    let Err(OperationError::Provider { response }) = Provider::MediaProviders(MediaProviders::Fal)
        .prepare(&OperationRequest::Chat(call), &deployment(), &catalog())
    else {
        panic!("expected stream rejection")
    };
    assert_eq!(
        response.body,
        b"fal_ai chat completions do not support streaming"
    );
}

fn fal_deployment(explicit: bool) -> Deployment {
    let environment = BTreeMap::from([
        ("FAL_AI_API_KEY".to_owned(), "env-secret".to_owned()),
        (
            "FAL_AI_API_BASE".to_owned(),
            "https://env.example".to_owned(),
        ),
    ]);
    let config = ConfigLoader {lookup: BTreeMap::<String,String>::new()}
        .load("model_list: []\nlitellm_settings:\n  headers: {x-global: inherited, authorization: caller}\n")
        .unwrap();
    let runtime = RegionalRuntime::new(
        &config,
        &client(),
        Arc::new(ModelCatalog::default()),
        LiveSecrets {
            lookup: Arc::new(SecretLookup::environment_only()),
            environment: Arc::new(AsyncMutex::new(environment)),
        },
    )
    .unwrap();
    let mut target = deployment();
    target.regional = Some(Arc::new(runtime));
    target.legacy = Some(LegacyInputs {
        settings: Arc::new(LegacySettings::from_config(&config, false)),
        base_configured: explicit,
        key_configured: explicit,
    });
    if !explicit {
        target.api_key = None;
        target.api_base.clear();
    }
    target
}

#[rstest]
#[case::env(false, "https://env.example/up", "Key env-secret")]
#[case::explicit(true, "http://127.0.0.1:9/v1/up", "Key configured-key")]
#[tokio::test]
async fn fal_runtime_settings(#[case] explicit: bool, #[case] url: &str, #[case] key: &str) {
    let mut target = fal_deployment(explicit);
    let OperationRequest::Chat(mut call) = chat() else {
        panic!("expected chat")
    };
    call.request = ChatRequest::parse(br#"{"model":"vision","messages":[{"role":"user","content":[{"type":"text","text":"read"},{"type":"image_url","image_url":{"url":"https://test.example/file"}}]}]}"#).unwrap();
    let request = OperationRequest::Chat(call);
    let provider = Provider::MediaProviders(MediaProviders::Fal);
    provider.credentials(&request, &mut target).await.unwrap();
    let PreparedRequest::Fal(plan) = provider.prepare(&request, &target, &catalog()).unwrap()
    else {
        panic!("expected Fal")
    };
    let http = &plan.chat.http;
    assert_eq!(http.url.as_str(), url);
    assert_eq!(http.headers.get("x-global").unwrap(), "inherited");
    assert_eq!(http.headers.get_all("authorization").iter().count(), 1);
    assert_eq!(http.headers.get("authorization").unwrap(), key);
}
