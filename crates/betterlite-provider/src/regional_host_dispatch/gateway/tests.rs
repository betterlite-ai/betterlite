#![cfg(test)]

mod live_credentials;
pub(crate) mod live_gigachat;
mod regional_calls;

use indexmap::IndexMap;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::{Config, ProxyTrust};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::lookup::resolve::split_model;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::params::ParameterError;
use betterlite_models::source::{CatalogProvenance, CatalogSnapshot, CatalogStore};
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::response::{
    AssistantMessage, ChatChoice, ChatResponse, ChatUsage, MessageProviderFields,
};
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_openai::text_completion_execution::http::headers::TextHeaders;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use rstest::rstest;
use secrecy::SecretString;
use tokio::net::TcpListener;
use url::Url;

use crate::anthropic_dispatch::tests::gateway::support::{environment_secrets, live_runtime};
use crate::azure_dispatch::call::Composition;
use crate::hosted_platform_dispatch::gateway::HostedPlatform;
use crate::operation::{ChatOperation, OperationError, OperationRequest};
use crate::prepared::PreparedRequest;
use crate::prepared::deployment::Deployment;
use crate::provider::{Adapter as _, Provider};
use crate::regional_host_dispatch::gigachat::{
    GigachatFilesSettings, GigachatTokenBearer, chat_config,
};
use crate::xai_mistral::XaiMistral;

use super::Regional;
use super::decode::client_reply;
use super::runtime::RegionalRuntime;

fn chat() -> OperationRequest {
    OperationRequest::Chat(Box::new(ChatOperation {
        model: String::from("up"),
        request: ChatRequest::parse(br#"{"model":"g","messages":[]}"#).expect("a chat request"),
        control: ControlOptions::default(),
    }))
}

fn deployment() -> Deployment {
    Deployment {
        model: String::from("up"),
        api_base: String::from("https://host"),
        endpoint: Url::parse("https://host/v1/chat/completions").expect("the endpoint"),
        api_key: None,
        authorization: None,
        organization: None,
        timeout: Duration::from_secs(30),
        max_retries: None,
        drop_params: None,
        additional_drop_params: Vec::new(),
        global_drop_params: false,
        openai_system_messages_first: false,
        provider_affinity_header: None,
        legacy: None,
        anthropic: None,
        regional: None,
        self_hosted: None,
        subscription: None,
        model_id: None,
        aws_environment: None,
    }
}

fn catalog() -> CatalogCapabilities {
    CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    }
}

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

#[rstest]
#[case::gigachat("gigachat", Regional::Gigachat)]
#[case::minimax("minimax", Regional::Minimax)]
#[case::nlp_cloud("nlp_cloud", Regional::NlpCloud)]
#[case::dashscope("dashscope", Regional::Dashscope)]
#[case::qwencloud("qwencloud", Regional::Qwencloud)]
#[case::qwen_ai_platform("qwen_ai_platform", Regional::QwenAiPlatform)]
#[case::ai21_chat("ai21_chat", Regional::Ai21Chat)]
#[case::modelscope("modelscope", Regional::Modelscope)]
#[case::tencent("tencent", Regional::Tencent)]
#[case::volcengine("volcengine", Regional::Volcengine)]
fn regional_slugs(#[case] slug: &str, #[case] member: Regional) {
    let composition = Arc::new(Composition::default());
    let provider = Provider::from_slug(slug, &composition).expect("a regional slug");
    assert_eq!(provider, Provider::Regional(member));
    assert_eq!(member.slug(), slug);
}

// Every member sends through the server's one runtime; a deployment without it keeps the slug's 501.
#[rstest]
#[case::gigachat(Regional::Gigachat)]
#[case::minimax(Regional::Minimax)]
#[case::nlp_cloud(Regional::NlpCloud)]
#[case::dashscope(Regional::Dashscope)]
#[case::qwencloud(Regional::Qwencloud)]
#[case::qwen_ai_platform(Regional::QwenAiPlatform)]
#[case::ai21_chat(Regional::Ai21Chat)]
#[case::modelscope(Regional::Modelscope)]
#[case::tencent(Regional::Tencent)]
#[case::volcengine(Regional::Volcengine)]
fn members_without_a_runtime_answer_unavailable(#[case] member: Regional) {
    let error = Provider::Regional(member)
        .prepare(&chat(), &deployment(), &catalog())
        .expect_err("a member without a runtime");
    let OperationError::UnavailableAdapter { provider } = error else {
        panic!("a member without a runtime answers UnavailableAdapter");
    };
    assert_eq!(provider, member.slug());
}

// The eight members B10232 builds prepare their call on the runtime the deployment carries.
#[rstest]
#[case::nlp_cloud(Regional::NlpCloud)]
#[case::dashscope(Regional::Dashscope)]
#[case::qwencloud(Regional::Qwencloud)]
#[case::qwen_ai_platform(Regional::QwenAiPlatform)]
#[case::ai21_chat(Regional::Ai21Chat)]
#[case::modelscope(Regional::Modelscope)]
#[case::tencent(Regional::Tencent)]
#[case::volcengine(Regional::Volcengine)]
fn built_members_prepare_a_chat_call(#[case] member: Regional) {
    let runtime = Arc::new(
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
    );
    let mut regional = deployment();
    regional.regional = Some(runtime);
    regional.model_id = Some(String::from("dep-regional"));
    let prepared = Provider::Regional(member)
        .prepare(&chat(), &regional, &catalog())
        .expect("the prepared call");
    assert!(matches!(prepared, PreparedRequest::Regional(_)));
}

// The uploader is kept per deployment, so a GigaChat call without the id cannot pick one and keeps the slug's 501.
#[test]
fn gigachat_without_an_id_answers_unavailable() {
    let runtime = Arc::new(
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
    );
    let mut regional = deployment();
    regional.regional = Some(runtime);
    let error = Provider::Regional(Regional::Gigachat)
        .prepare(&chat(), &regional, &catalog())
        .expect_err("a deployment without a model id");
    let OperationError::UnavailableAdapter { provider } = error else {
        panic!("a missing model id answers UnavailableAdapter");
    };
    assert_eq!(provider, "gigachat");
}

#[test]
fn standalone_handles_share_the_default_downloader() {
    let reader = live_gigachat::manager(&[]);
    let runtime = live_gigachat::live_runtime(&config(), &reader, None, BTreeMap::new());
    let settings = GigachatFilesSettings {
        api_base: None,
        api_base_env: None,
        credentials: None,
    };
    let first = runtime.uploader("deployment-1", &settings);
    let second = runtime.uploader("deployment-1", &settings);
    let other = runtime.uploader("deployment-2", &settings);
    assert!(Arc::ptr_eq(&first, &second));
    assert!(!Arc::ptr_eq(&first, &other));
}

// Authentication chooses the cached uploader, while each pending request stays private.
#[tokio::test]
async fn one_uploader_per_deployment() {
    let reader = live_gigachat::manager(&[("GIGACHAT_ACCESS_TOKEN", "same-account")]);
    let runtime = live_gigachat::live_runtime(&config(), &reader, None, BTreeMap::new());
    let settings = GigachatFilesSettings {
        api_base: Some("https://gigachat.example/api/v1"),
        api_base_env: None,
        credentials: None,
    };
    let bearer = GigachatTokenBearer {
        tokens: Arc::clone(&runtime.tokens),
    };
    let latest = || {
        let cached = runtime.uploaders.lock().unwrap();
        Arc::clone(cached.last().unwrap().1)
    };
    let first = runtime.uploader("deployment-1", &settings);
    let initial = chat_config(&bearer, &*first);
    initial.bearer.access_token(None).await.unwrap();
    let stored = latest();
    let second = runtime.uploader("deployment-1", &settings);
    let repeated = chat_config(&bearer, &*second);
    repeated.bearer.access_token(None).await.unwrap();
    assert!(Arc::ptr_eq(&stored, &latest()));
    let other = runtime.uploader("deployment-2", &settings);
    let distinct = chat_config(&bearer, &*other);
    distinct.bearer.access_token(None).await.unwrap();
    assert!(!Arc::ptr_eq(&stored, &latest()));
}

// The hand-written Debug names the type and stops there: the token cache and the uploaders never print.
#[test]
fn debug_text_names_only_the_runtime() {
    let runtime = RegionalRuntime::new(
        &config(),
        &client(),
        Arc::new(ModelCatalog::default()),
        LiveSecrets {
            lookup: Arc::new(SecretLookup::environment_only()),
            environment: Arc::default(),
        },
    )
    .expect("the runtime");
    assert_eq!(format!("{runtime:?}"), "RegionalRuntime { .. }");
}

const MODEL_COSTS: &str = r#"{
    "minimax/MiniMax-M2": {"litellm_provider": "minimax", "mode": "chat", "supports_reasoning": true},
    "tencent/minimax-m3": {"litellm_provider": "tencent", "mode": "chat", "supports_reasoning": true, "supports_adaptive_thinking": true},
    "minimax/speech-02-hd": {"litellm_provider": "minimax", "mode": "audio_speech"}
}"#;

#[test]
fn regional_runtime_follows_a_swapped_cost_map() {
    let snapshot = |bytes: &[u8]| {
        let catalog = ModelCatalog::parse(bytes, UnknownFields::Reject).unwrap();
        Arc::new(CatalogSnapshot::from(Arc::new(catalog)))
    };
    let store = Arc::new(CatalogStore::from(snapshot(
        br#"{"bare":{"litellm_provider":"minimax","mode":"chat"}}"#,
    )));
    let runtime = RegionalRuntime::new(
        &config(),
        &client(),
        Arc::clone(&store),
        LiveSecrets {
            lookup: Arc::new(SecretLookup::environment_only()),
            environment: Arc::default(),
        },
    )
    .unwrap();
    let resolve = || split_model(&runtime.model_cost.load().catalog, "bare").provider;
    assert_eq!(resolve().as_deref(), Some("minimax"));
    assert!(
        !runtime
            .reasoning_flags("bare", "minimax")
            .supports_reasoning
    );
    store.store(snapshot(
        br#"{"bare":{"litellm_provider":"tencent","mode":"chat","supports_reasoning":true}}"#,
    ));
    assert_eq!(resolve().as_deref(), Some("tencent"));
    assert!(
        runtime
            .reasoning_flags("bare", "tencent")
            .supports_reasoning
    );
}

#[test]
fn hosted_chat_follows_a_swapped_cost_map() {
    let store = Arc::new(CatalogStore::default());
    let mut runtime = RegionalRuntime::new(
        &config(),
        &client(),
        Arc::clone(&store),
        LiveSecrets {
            lookup: Arc::new(SecretLookup::environment_only()),
            environment: Arc::default(),
        },
    )
    .unwrap();
    let source = r#"{"accounts/fireworks/models/fixture":{"litellm_provider":"fireworks_ai","mode":"chat","supports_function_calling":false}}"#;
    runtime.hosted.catalog =
        Arc::new(ModelCatalog::parse(source.as_bytes(), UnknownFields::Reject).unwrap());
    let mut deployment = deployment();
    deployment.model = String::from("accounts/fireworks/models/fixture");
    deployment.api_key = Some(SecretString::from("fixture-key"));
    deployment.regional = Some(Arc::new(runtime));
    let request = OperationRequest::Chat(Box::new(ChatOperation {
        model: deployment.model.clone(),
        request: ChatRequest::parse(br#"{"messages":[{"role":"user","content":"hi"}],"tools":[{"type":"function","function":{"name":"lookup"}}]}"#).unwrap(),
        control: ControlOptions::default(),
    }));
    let provider = Provider::HostedPlatform(HostedPlatform::FireworksAi);
    let Err(OperationError::Parameters {
        source: ParameterError::Unsupported { names, .. },
    }) = provider.prepare(&request, &deployment, &catalog())
    else {
        panic!("the fixed fallback rejects tools");
    };
    assert_eq!(names, ["tools"]);
    let updated = source.replace("false", "true");
    let models = ModelCatalog::parse(updated.as_bytes(), UnknownFields::Reject).unwrap();
    store.store(Arc::new(CatalogSnapshot::from(Arc::new(models))));
    assert!(matches!(
        provider.prepare(&request, &deployment, &catalog()).unwrap(),
        PreparedRequest::HostedPlatform(_)
    ));
}

// litellm.supports_reasoning: the cost map's MiniMax-M2 record reasons, and a minimax record without the flag does not.
#[test]
fn the_cost_map_answers_supports_reasoning() {
    let catalog = ModelCatalog::parse(MODEL_COSTS.as_bytes(), UnknownFields::Reject)
        .expect("the model cost map");
    let runtime = RegionalRuntime::new(
        &config(),
        &client(),
        Arc::new(catalog),
        LiveSecrets {
            lookup: Arc::new(SecretLookup::environment_only()),
            environment: Arc::default(),
        },
    )
    .expect("the runtime");
    let reasoning = runtime.reasoning_flags("MiniMax-M2", "minimax");
    assert!(reasoning.supports_reasoning);
    assert!(!reasoning.supports_adaptive_thinking);
    let adaptive = runtime.reasoning_flags("minimax-m3", "tencent");
    assert!(adaptive.supports_reasoning);
    assert!(adaptive.supports_adaptive_thinking);
    let speech = runtime.reasoning_flags("speech-02-hd", "minimax");
    assert!(!speech.supports_reasoning);
    assert!(!speech.supports_adaptive_thinking);
    let unmapped = runtime.reasoning_flags("missing", "tencent");
    assert!(!unmapped.supports_reasoning);
    assert!(!unmapped.supports_adaptive_thinking);
}

fn original_reply() -> ChatResponse {
    ChatResponse {
        id: String::from("chat-1"),
        object: String::from("chat.completion"),
        created: 7,
        model: String::from("g"),
        choices: vec![original_choice()],
        usage: ChatUsage::default(),
        system_fingerprint: None,
        service_tier: None,
        extra: IndexMap::new(),
    }
}

fn original_choice() -> ChatChoice {
    ChatChoice {
        index: 0,
        message: AssistantMessage {
            role: String::from("assistant"),
            content: Some(String::from("hi")),
            tool_calls: None,
            annotations: None,
            audio: None,
            refusal: None,
            reasoning_content: None,
            provider_specific_fields: MessageProviderFields::default(),
        },
        finish_reason: Some(String::from("stop")),
        logprobs: None,
        provider_specific_fields: BTreeMap::new(),
    }
}

// GigaChat's transform passes no map, so neither the choice nor its message carries the key.
#[test]
fn an_empty_choice_level_provider_specific_fields_is_left_out() {
    let answer = client_reply(original_reply(), false).expect("the client answer");
    assert_eq!(
        serde_json::to_string(&answer).expect("the answer serializes"),
        r#"{"id":"chat-1","object":"chat.completion","created":7,"model":"g","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":0,"completion_tokens":0,"total_tokens":0}}"#
    );
}

// A finish reason LiteLLM mapped keeps its raw value on the choice, so a non-empty map stays.
#[test]
fn a_mapped_finish_reason_keeps_its_native_value() {
    let mut reply = original_reply();
    reply.choices[0].finish_reason = Some(String::from("length"));
    reply.choices[0].provider_specific_fields.insert(
        String::from("native_finish_reason"),
        serde_json::json!("max_tokens"),
    );
    let answer = client_reply(reply, false).expect("the client answer");
    assert_eq!(
        serde_json::to_string(&answer).expect("the answer serializes"),
        r#"{"id":"chat-1","object":"chat.completion","created":7,"model":"g","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"length","provider_specific_fields":{"native_finish_reason":"max_tokens"}}],"usage":{"prompt_tokens":0,"completion_tokens":0,"total_tokens":0}}"#
    );
}

// MiniMax's handler built the empty dict, and the message keeps its annotations, audio and refusal.
#[test]
fn a_minimax_choice_keeps_the_empty_provider_specific_fields() {
    let mut reply = original_reply();
    let message = &mut reply.choices[0].message;
    message.annotations = Some(vec![
        serde_json::from_str(r#"{"type": "url_citation"}"#).expect("the citation object"),
    ]);
    message.audio = Some(serde_json::from_str(r#"{"id": "audio-1"}"#).expect("the audio object"));
    message.provider_specific_fields = MessageProviderFields {
        refusal: Some(String::from("no")),
    };
    let answer = client_reply(reply, true).expect("the client answer");
    assert_eq!(
        serde_json::to_string(&answer).expect("the answer serializes"),
        r#"{"id":"chat-1","object":"chat.completion","created":7,"model":"g","choices":[{"index":0,"message":{"role":"assistant","content":"hi","annotations":[{"type":"url_citation"}],"audio":{"id":"audio-1"},"provider_specific_fields":{"refusal":"no"}},"finish_reason":"stop","provider_specific_fields":{}}],"usage":{"prompt_tokens":0,"completion_tokens":0,"total_tokens":0}}"#
    );
}

// a Mistral deployment whose regional and Anthropic runtimes read one store
pub(crate) fn live_mistral() -> (Arc<CatalogStore>, Deployment) {
    let config = config();
    let client = client();
    let store = Arc::new(CatalogStore::default());
    let secrets = || environment_secrets(BTreeMap::new());
    let regional = RegionalRuntime::new(&config, &client, Arc::clone(&store), secrets()).unwrap();
    let anthropic = live_runtime(&config, &client, Arc::clone(&store), secrets());
    let fields = r#"{"model":"mistral/mistral-live","api_key":"secret","api_base":"https://example.com/v1"}"#;
    let mut deployment = Deployment::from_params(serde_json::from_str(fields).unwrap()).unwrap();
    deployment.anthropic = Some(Arc::new(anthropic));
    deployment.regional = Some(Arc::new(regional));
    (store, deployment)
}

pub(crate) fn swapped_chat(
    store: &CatalogStore,
    deployment: &Deployment,
    source: &str,
) -> OperationRequest {
    store.store(Arc::new(CatalogSnapshot {
        catalog: Arc::new(ModelCatalog::parse(source.as_bytes(), UnknownFields::Reject).unwrap()),
        cost_map: Arc::new(ModelCostMap::parse(source.as_bytes()).unwrap()),
        provenance: CatalogProvenance::default(),
    }));
    OperationRequest::Chat(Box::new(ChatOperation {
        model: deployment.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(br#"{"model":"alias","messages":[{"role":"user","content":"hi"}],"reasoning_effort":"medium"}"#).unwrap(),
    }))
}

#[test]
fn mistral_refuses_reasoning_effort_a_qualified_entry_turns_off() {
    let (store, deployment) = live_mistral();
    let source = r#"{"mistral/mistral-canonical":{"litellm_provider":"mistral","mode":"chat","supports_reasoning":false,"aliases":["mistral/mistral-live"]},"mistral-live":{"litellm_provider":"mistral","mode":"chat","supports_reasoning":true}}"#;
    let chat = swapped_chat(&store, &deployment, source);
    let Err(OperationError::Parameters {
        source: ParameterError::Unsupported { names, .. },
    }) = XaiMistral.prepare(&chat, &deployment, &catalog())
    else {
        panic!("an explicit false must not fall back to the bare entry")
    };
    assert_eq!(names, ["reasoning_effort".to_owned()]);
}

#[tokio::test]
async fn text_headers() {
    gigachat_headers().await;
    dashscope_headers();
}

fn dashscope_headers() {
    use crate::prepared::tests::text_headers as fixture;

    use super::{Call, RegionalRequest};
    let mut target = deployment();
    let secrets = LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::default(),
    };
    target.regional = Some(Arc::new(
        RegionalRuntime::new(
            &config(),
            &client(),
            Arc::new(ModelCatalog::default()),
            secrets,
        )
        .unwrap(),
    ));
    target.model_id = Some(String::from("dep-regional"));
    let mut operation = chat();
    fixture::supply(&mut operation);
    let prepared = Provider::Regional(Regional::Dashscope)
        .prepare(&operation, &target, &catalog())
        .unwrap();
    let PreparedRequest::Regional(plan) = prepared else {
        panic!("expected regional call")
    };
    let Call::Compatible(sent) = plan.call else {
        panic!("expected compatible chat")
    };
    fixture::wire(&sent.chat.http.headers, &sent.chat.http.body);
    let RegionalRequest::Chat(copy) = plan.request else {
        panic!("expected retained chat")
    };
    fixture::private(&copy);
}

async fn gigachat_headers() {
    use super::{Call, RegionalRequest};
    use crate::prepared::tests::text_headers as fixture;
    use betterlite_context::non_default_params::Params;
    use betterlite_openai::text_completion_request::CompletionRequest;
    let runtime = regional_calls::token_runtime();
    let (listener, base) = regional_calls::loopback().await;
    let target = regional_calls::regional_entry("GigaChat-2", &base, runtime);
    let mut operation = regional_calls::chat_request(regional_calls::CHAT, false);
    let text = CompletionRequest::parse(br#"{"prompt":"hi","extra_headers":{"x-trace":"visible","CoOkIe":"credential-sentinel","X-McP-AuTh":"mcp-secret","authorization":"untrusted"}}"#).unwrap();
    let headers = TextHeaders::prepare(&text, &Params::new(), "gigachat", None).unwrap();
    fixture::attach(&mut operation, headers);
    let prepared = Provider::Regional(Regional::Gigachat)
        .prepare(&operation, &target, &catalog())
        .unwrap();
    let PreparedRequest::Regional(plan) = &prepared else {
        panic!("expected regional call")
    };
    let RegionalRequest::Chat(copy) = &plan.request else {
        panic!("expected retained chat")
    };
    fixture::private(copy);
    let Call::Gigachat(call) = &plan.call else {
        panic!("expected GigaChat")
    };
    assert!(call.call.headers.is_none());
    sensitive_gigachat(&target, call.text_headers.as_deref().unwrap()).await;
    capture_gigachat(listener, &prepared, &target).await;
}

async fn capture_gigachat(listener: TcpListener, prepared: &PreparedRequest, target: &Deployment) {
    use crate::prepared::tests::text_headers as fixture;
    let provider = Provider::Regional(Regional::Gigachat);
    let transport = client();
    let reply = regional_calls::reply(
        500,
        "application/json",
        r#"{"message":"overloaded","status":500}"#,
    );
    let (result, (head, body)) = tokio::join!(
        provider.execute(&transport, prepared, target),
        regional_calls::serve_once(listener, &reply)
    );
    assert!(matches!(result, Err(OperationError::Provider { .. })));
    assert!(head.contains("x-trace: visible"));
    assert!(head.contains("cookie: credential-sentinel"));
    assert!(head.contains("x-mcp-auth: mcp-secret"));
    assert!(head.contains("authorization: Bearer route-token"));
    assert!(!head.contains("untrusted"));
    fixture::clean(&body);
    assert!(!str::from_utf8(&body).unwrap().contains("mcp-secret"));
}

async fn sensitive_gigachat(target: &Deployment, text: &TextHeaders) {
    use super::execute::build_outbound;
    use betterlite_openai::gigachat_chat::request::{CompletionInput, completion_request};
    use betterlite_openai::openai_base_config::Object;
    let runtime = target.regional.as_ref().unwrap();
    let settings = GigachatFilesSettings {
        api_base: Some(&target.api_base),
        api_base_env: None,
        credentials: target.api_key.as_ref(),
    };
    let uploader = runtime.uploader("dep-regional", &settings);
    let bearer = GigachatTokenBearer {
        tokens: Arc::clone(&runtime.tokens),
    };
    let config = chat_config(&bearer, &*uploader);
    let input = CompletionInput {
        model: &target.model,
        messages: &[],
        api_base: settings.api_base,
        env_base: None,
        api_key: settings.credentials,
        caller_headers: &BTreeMap::new(),
        optional_params: &Object::new(),
    };
    let built = completion_request(&config, &input).await.unwrap();
    let sent = build_outbound(&built, Some(text), target.timeout).unwrap();
    assert!(sent.headers["cookie"].is_sensitive());
    assert_eq!(sent.headers["x-mcp-auth"], "mcp-secret");
    assert!(sent.headers["x-mcp-auth"].is_sensitive());
    assert_eq!(sent.headers["authorization"], "Bearer route-token");
    assert!(sent.headers["authorization"].is_sensitive());
}

#[rstest]
#[case::configured(br#"{"prompt":"hi"}"#, true, "x-default", "global", 1)]
#[case::keyed(br#"{"prompt":"hi","headers":{"Authorization":"Bearer caller","authorization":"Bearer other","x-trace":"explicit"}}"#, true, "x-trace", "explicit", 1)]
#[case::unkeyed(br#"{"prompt":"hi","headers":{"Authorization":"Bearer caller","authorization":"Bearer other","x-trace":"explicit"}}"#, false, "x-trace", "explicit", 2)]
#[tokio::test]
async fn edenai_authentication_and_header_fallback(
    #[case] source: &[u8],
    #[case] keyed: bool,
    #[case] name: &str,
    #[case] value: &str,
    #[case] count: usize,
) {
    use crate::prepared::tests::text_headers as fixture;
    use betterlite_context::non_default_params::Params;
    use betterlite_openai::text_completion_request::CompletionRequest;
    let mut runtime = regional_calls::token_runtime();
    Arc::get_mut(&mut runtime).unwrap().keys.headers = Some(BTreeMap::from([(
        String::from("x-default"),
        String::from("global"),
    )]));
    let mut target = fixture::target("openai/gpt-4o");
    target.regional = Some(runtime);
    if !keyed {
        target.api_key = None;
    }
    let provider = Provider::from_slug("edenai", &Arc::default()).unwrap();
    let mut request = fixture::chat("openai/gpt-4o");
    let text = CompletionRequest::parse(source).unwrap();
    let protected = TextHeaders::prepare(&text, &Params::new(), "edenai", None).unwrap();
    fixture::attach(&mut request, protected);
    let prepared = provider.prepare(&request, &target, &catalog()).unwrap();
    let PreparedRequest::Chat(plan) = prepared else {
        panic!("expected EdenAI chat")
    };
    let sent = &plan.http.headers;
    assert_eq!(sent[name], value);
    assert_eq!(sent.contains_key("x-default"), name == "x-default");
    assert_eq!(sent.get_all("authorization").iter().count(), count);
    if keyed {
        assert_eq!(sent["authorization"], "Bearer provider-key");
    }
}
