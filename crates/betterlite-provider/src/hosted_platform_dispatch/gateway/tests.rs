#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_models::catalog::{BundledCatalog, ModelCatalog};
use betterlite_models::controls::call_params::DropParams;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::params::ParameterError;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::{ChatDeployment, OpenAiDefaults};
use betterlite_openai::embedding::EmbeddingRequest;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use futures_util::StreamExt as _;
use http::header::AUTHORIZATION;
use rstest::rstest;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinSet;

use crate::azure_dispatch::call::Composition;
use crate::azure_dispatch::call_environment::PrepareWithSecrets as _;
use crate::operation::{
    ChatCompletion, ChatOperation, EmbeddingOperation, OperationError, OperationRequest,
    OperationResult,
};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::provider::{Adapter as _, Provider};
use crate::regional_host_dispatch::gateway::RegionalResult;
use crate::regional_host_dispatch::gateway::prepare::TEXT_COMPLETION_STREAM_ABSENT;
use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;

use super::HostedPlatform;

mod live_credentials;
mod reply;
mod request_headers;

fn composition() -> Arc<Composition> {
    Arc::new(Composition::default())
}

// Every slug get_llm_provider knows for a hosted platform resolves to its own member of the one adapter.
#[rstest]
#[case::fireworks_ai("fireworks_ai", HostedPlatform::FireworksAi)]
#[case::together_ai("together_ai", HostedPlatform::TogetherAi)]
#[case::groq("groq", HostedPlatform::Groq)]
#[case::cloudflare("cloudflare", HostedPlatform::Cloudflare)]
#[case::perplexity("perplexity", HostedPlatform::Perplexity)]
#[case::nvidia_nim("nvidia_nim", HostedPlatform::NvidiaNim)]
fn hosted_slugs(#[case] slug: &str, #[case] platform: HostedPlatform) {
    let provider = Provider::from_slug(slug, &composition()).expect("a hosted platform slug");
    assert_eq!(provider, Provider::HostedPlatform(platform));
    assert_eq!(platform.endpoint().slug, slug);
    assert_eq!(HostedPlatform::NAME, "hosted_platform");
}

// A lookalike slug is not one of the six, so it keeps its own 501 rather than reaching a hosted host.
#[rstest]
#[case::fireworks("fireworks")]
#[case::togetherai("togetherai")]
#[case::nvidia("nvidia")]
#[case::groq_case("GROQ")]
fn foreign_slugs(#[case] slug: &str) {
    let error = Provider::from_slug(slug, &composition()).expect_err("no hosted platform");
    let OperationError::UnavailableAdapter { provider } = error else {
        panic!("an unknown slug answers UnavailableAdapter");
    };
    assert_eq!(provider, slug);
    assert!(
        slug.parse::<ProviderId>().is_err(),
        "{slug} is not a provider id"
    );
}

fn runtime() -> Arc<RegionalRuntime> {
    runtime_with_lookup(BTreeMap::from([(
        String::from("CLOUDFLARE_ACCOUNT_ID"),
        String::from("acct"),
    )]))
}

fn runtime_with_lookup(lookup: BTreeMap<String, String>) -> Arc<RegionalRuntime> {
    let proxy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(proxy)).unwrap();
    let config = ConfigLoader {
        lookup: lookup.clone(),
    }
    .load("model_list: []\n")
    .unwrap();
    let secrets = LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(lookup)),
    };
    Arc::new(
        RegionalRuntime::new(&config, &client, Arc::new(ModelCatalog::default()), secrets).unwrap(),
    )
}

fn deployment(model: &str, with_runtime: bool) -> Deployment {
    let json = |text: &str| JsonValue::Text(String::from(text));
    let mut entry = Deployment::from_params(indexmap::IndexMap::from([
        (String::from("model"), json(model)),
        (String::from("api_base"), json("https://host/v1")),
        (String::from("api_key"), json("key")),
    ]))
    .unwrap();
    if with_runtime {
        entry.regional = Some(runtime());
    }
    entry
}

fn experimental_deployment(model: &str) -> Deployment {
    let mut entry = deployment(model, true);
    Arc::get_mut(entry.regional.as_mut().unwrap())
        .unwrap()
        .hosted
        .experimental_handler = true;
    entry
}

fn routed_deployment(platform: HostedPlatform, model: &str, base: &str) -> (Provider, Deployment) {
    routed_deployment_with_lookup(
        platform,
        model,
        base,
        Some("key"),
        BTreeMap::from([(String::from("CLOUDFLARE_ACCOUNT_ID"), String::from("acct"))]),
    )
}

fn routed_deployment_with_lookup(
    platform: HostedPlatform,
    model: &str,
    base: &str,
    api_key: Option<&str>,
    environment: BTreeMap<String, String>,
) -> (Provider, Deployment) {
    let catalog = ModelCatalog::default();
    let model_names = BTreeSet::new();
    let custom_providers = BTreeSet::new();
    let context = ResolutionContext {
        catalog: &catalog,
        known_model_names: &model_names,
        custom_providers: &custom_providers,
        environment: &environment,
        registry: JSONProviderRegistry::default(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::default(),
    };
    let slug = platform.endpoint().slug;
    let listed = ModelDeployment {
        model_name: String::from("hosted-model"),
        litellm_params: LiteLlmParams {
            ssl_verify: None,
            model: Some(format!("{slug}/{model}")),
            api_base: Some(String::from(base)),
            api_key: api_key.map(secrecy::SecretString::from),
            api_version: None,
            timeout: None,
            stream_timeout: None,
            max_retries: None,
            rpm: None,
            tpm: None,
            weight: None,
        },
        model_info: ModelInfo::default(),
    };
    let resolved =
        ChatDeployment::resolve_with(&listed, &OpenAiDefaults::default(), None, &context).unwrap();
    let provider = Provider::from_deployment(&resolved, &composition()).unwrap();
    let mut deployed = Deployment::from_chat(&resolved);
    deployed.regional = Some(runtime_with_lookup(environment));
    (provider, deployed)
}

fn catalog() -> CatalogCapabilities {
    CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    }
}

fn chat(model: &str, stream: bool, extra: &str) -> OperationRequest {
    let body = format!(
        "{{\"model\":\"client\",\"messages\":[{{\"role\":\"user\",\"content\":\"hi\"}}],\"stream\":{stream}{extra}}}"
    );
    let operation = Box::new(ChatOperation {
        model: String::from(model),
        request: ChatRequest::parse(body.as_bytes()).unwrap(),
        control: ControlOptions::default(),
    });
    if stream {
        OperationRequest::Stream(operation)
    } else {
        OperationRequest::Chat(operation)
    }
}

fn prepared_body(
    platform: HostedPlatform,
    model: &str,
    stream: bool,
    extra: &str,
    entry: &Deployment,
) -> Object {
    let prepared = Provider::HostedPlatform(platform)
        .prepare(&chat(model, stream, extra), entry, &catalog())
        .unwrap();
    let PreparedRequest::HostedPlatform(sent) = prepared else {
        panic!("hosted chat request");
    };
    serde_json::from_slice(&sent.chat.http.body).unwrap()
}

fn prepare_chat(platform: HostedPlatform, model: &str, stream: bool) {
    let prepared = Provider::HostedPlatform(platform)
        .prepare(
            &chat(model, stream, ""),
            &deployment(model, true),
            &catalog(),
        )
        .unwrap();
    let PreparedRequest::HostedPlatform(sent) = prepared else {
        panic!("hosted request");
    };
    assert_eq!(sent.stream, stream);
    assert!(sent.chat.http.url.path().ends_with("/chat/completions"));
    assert_eq!(
        sent.chat.http.headers.get(AUTHORIZATION).unwrap(),
        "Bearer key"
    );
    let body: Object = serde_json::from_slice(&sent.chat.http.body).unwrap();
    assert_eq!(body.get("model").and_then(Json::as_str), Some(model));
    let Some(Json::List(messages)) = body.get("messages") else {
        panic!("the chat body's messages");
    };
    assert_eq!(messages.len(), 1);
    let Some(Json::Object(message)) = messages.first() else {
        panic!("the chat body's first message");
    };
    assert_eq!(message.get("content").and_then(Json::as_str), Some("hi"));
}

async fn upstream_reply(
    listener: TcpListener,
    response: &'static [u8],
    content_type: &'static str,
) -> String {
    let (mut socket, _) = listener.accept().await.unwrap();
    let mut request = Vec::new();
    while !request.ends_with(b"\r\n\r\n") {
        request.push(socket.read_u8().await.unwrap());
    }
    let header = String::from_utf8(request.clone()).unwrap();
    let content_length = header
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().unwrap())
        })
        .unwrap();
    let mut body = vec![0_u8; content_length];
    socket.read_exact(&mut body).await.unwrap();
    request.extend(body);
    socket
        .write_all(
            format!(
                "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                response.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    socket.write_all(response).await.unwrap();
    String::from_utf8(request).unwrap()
}

fn outbound_client() -> ProxiedClient {
    let proxy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    ProxiedClient::outbound(&Arc::new(proxy)).unwrap()
}

async fn live_chat(platform: HostedPlatform, model: &str) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut server = JoinSet::new();
    server.spawn(upstream_reply(listener, br#"{"id":"reply","object":"chat.completion","created":1,"model":"upstream","choices":[{"index":0,"message":{"role":"assistant","content":"answer"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#, "application/json"));
    let (provider, entry) = routed_deployment(platform, model, &format!("http://{address}/v1"));
    assert_eq!(provider, Provider::HostedPlatform(platform));
    let operation = chat(model, false, "");
    let prepared = provider.prepare(&operation, &entry, &catalog()).unwrap();
    let PreparedRequest::HostedPlatform(sent) = &prepared else {
        panic!("hosted chat request")
    };
    assert!(sent.chat.http.url.path().ends_with("/chat/completions"));
    let upstream = provider
        .execute(&outbound_client(), &prepared, &entry)
        .await
        .unwrap();
    let request = server.join_next().await.unwrap().unwrap();
    assert!(request.contains("/chat/completions"), "{request}");
    assert!(request.contains("Bearer key"), "{request}");
    assert!(request.contains(model), "{request}");
    let OperationResult::Chat(ChatCompletion::OpenAi(reply)) =
        provider.decode(&prepared, upstream).unwrap()
    else {
        panic!("hosted chat reply")
    };
    assert_eq!(reply.model, "client");
    assert_eq!(
        reply.choices.first().unwrap().message.content.as_deref(),
        Some("answer")
    );
}

async fn live_stream(platform: HostedPlatform, model: &str) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut server = JoinSet::new();
    server.spawn(upstream_reply(listener, b"data: {\"id\":\"chunk-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"upstream\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"answer\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n", "text/event-stream"));
    let (provider, entry) = routed_deployment(platform, model, &format!("http://{address}/v1"));
    assert_eq!(provider, Provider::HostedPlatform(platform));
    let operation = chat(model, true, "");
    let prepared = provider.prepare(&operation, &entry, &catalog()).unwrap();
    let upstream = provider
        .execute(&outbound_client(), &prepared, &entry)
        .await
        .unwrap();
    let request = server.join_next().await.unwrap().unwrap();
    assert!(request.contains("\"stream\":true"), "{request}");
    let result = provider.decode(&prepared, upstream).unwrap();
    let mut bytes = Vec::new();
    if let OperationResult::Regional(RegionalResult::Stream(mut frames)) = result {
        while let Some(frame) = frames.next().await {
            bytes.extend(frame.unwrap());
        }
    } else if let OperationResult::Stream(stream) = result {
        let mut chunks = stream.body_stream();
        while let Some(chunk) = chunks.next().await {
            bytes.extend(chunk.unwrap());
        }
    } else {
        panic!("hosted streaming result");
    }
    assert!(String::from_utf8(bytes).unwrap().contains("answer"));
}

#[rstest]
#[case::fireworks_ai(
    HostedPlatform::FireworksAi,
    "accounts/fireworks/models/llama-v3p1-8b-instruct"
)]
#[case::together_ai(HostedPlatform::TogetherAi, "meta-llama/Llama-3.3-70B-Instruct-Turbo")]
#[case::groq(HostedPlatform::Groq, "llama-3.1-8b-instant")]
#[case::cloudflare(HostedPlatform::Cloudflare, "@cf/meta/llama-3.1-8b-instruct")]
#[case::perplexity(HostedPlatform::Perplexity, "sonar")]
#[case::nvidia_nim(HostedPlatform::NvidiaNim, "nvidia/nemotron-4-340b-instruct")]
#[tokio::test]
async fn routed_chat(#[case] platform: HostedPlatform, #[case] model: &str) {
    prepare_chat(platform, model, false);
    live_chat(platform, model).await;
}
#[rstest]
#[case::fireworks_ai(
    HostedPlatform::FireworksAi,
    "accounts/fireworks/models/llama-v3p1-8b-instruct"
)]
#[case::together_ai(HostedPlatform::TogetherAi, "meta-llama/Llama-3.3-70B-Instruct-Turbo")]
#[case::groq(HostedPlatform::Groq, "llama-3.1-8b-instant")]
#[case::cloudflare(HostedPlatform::Cloudflare, "@cf/meta/llama-3.1-8b-instruct")]
#[case::perplexity(HostedPlatform::Perplexity, "sonar")]
#[case::nvidia_nim(HostedPlatform::NvidiaNim, "nvidia/nemotron-4-340b-instruct")]
#[tokio::test]
async fn streamed_chat(#[case] platform: HostedPlatform, #[case] model: &str) {
    prepare_chat(platform, model, true);
    live_stream(platform, model).await;
}

#[test]
fn chat_parameter_policy() {
    Provider::HostedPlatform(HostedPlatform::Perplexity)
        .prepare(
            &chat("sonar", false, ",\"logprobs\":true"),
            &deployment("sonar", true),
            &catalog(),
        )
        .unwrap_err();
    let mut drop_unsupported = deployment("sonar", true);
    drop_unsupported.drop_params = Some(DropParams::Flag(true));
    let dropped = Provider::HostedPlatform(HostedPlatform::Perplexity)
        .prepare(
            &chat("sonar", false, ",\"logprobs\":true"),
            &drop_unsupported,
            &catalog(),
        )
        .unwrap();
    let PreparedRequest::HostedPlatform(dropped_request) = dropped else {
        panic!("Perplexity chat request")
    };
    let body: Object = serde_json::from_slice(&dropped_request.chat.http.body).unwrap();
    assert!(body.get("logprobs").is_none());
}

#[test]
fn chat_parameter_policy_nvidia() {
    let nvidia = Provider::HostedPlatform(HostedPlatform::NvidiaNim)
        .prepare(
            &chat(
                "nvidia/nemotron-4-340b-instruct",
                false,
                ",\"max_completion_tokens\":64",
            ),
            &deployment("nvidia/nemotron-4-340b-instruct", true),
            &catalog(),
        )
        .unwrap();
    let PreparedRequest::HostedPlatform(nvidia_request) = nvidia else {
        panic!("NVIDIA chat request")
    };
    let body: Object = serde_json::from_slice(&nvidia_request.chat.http.body).unwrap();
    assert_eq!(
        body.get("max_tokens"),
        Some(&Json::Number(serde_json::Number::from(64_u64)))
    );
    assert!(body.get("max_completion_tokens").is_none());
}

#[test]
fn chat_parameter_policy_together() {
    let together = Provider::HostedPlatform(HostedPlatform::TogetherAi)
        .prepare(
            &chat(
                "meta-llama/Llama-3.3-70B-Instruct-Turbo",
                false,
                ",\"extra_body\":{\"provider_option\":\"kept\"}",
            ),
            &deployment("meta-llama/Llama-3.3-70B-Instruct-Turbo", true),
            &catalog(),
        )
        .unwrap();
    let PreparedRequest::HostedPlatform(together_request) = together else {
        panic!("Together chat request")
    };
    let body: Object = serde_json::from_slice(&together_request.chat.http.body).unwrap();
    assert_eq!(
        body.get("provider_option").and_then(Json::as_str),
        Some("kept")
    );
}

#[rstest]
#[case::fireworks_ai(
    HostedPlatform::FireworksAi,
    "nomic-ai/nomic-embed-text-v1.5",
    r#"{"model":"client","input":"hi","dimensions":256}"#
)]
#[case::together_ai(
    HostedPlatform::TogetherAi,
    "BAAI/bge-base-en-v1.5",
    r#"{"model":"client","input":"hi","encoding_format":"float","truncate":null,"extra_body":{"provider_option":"kept"}}"#
)]
#[case::nvidia_nim_options(
    HostedPlatform::NvidiaNim,
    "nvidia/nv-embedqa-e5-v5",
    r#"{"model":"client","input":"hi","input_type":"query","truncate":"END"}"#
)]
#[case::perplexity(
    HostedPlatform::Perplexity,
    "pplx-embed-v1-0.6b",
    r#"{"model":"client","input":"hi"}"#
)]
fn routed_embeddings(#[case] platform: HostedPlatform, #[case] model: &str, #[case] input: &str) {
    let request = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: String::from(model),
        request: serde_json::from_str::<EmbeddingRequest>(input).unwrap(),
    }));
    let prepared = Provider::HostedPlatform(platform)
        .prepare(&request, &deployment(model, true), &catalog())
        .unwrap();
    if let PreparedRequest::HostedPlatform(sent) = prepared {
        assert!(sent.chat.http.url.path().ends_with("/embeddings"));
        assert_eq!(
            sent.chat.http.headers.get(AUTHORIZATION).unwrap(),
            "Bearer key"
        );
        let body: Object = serde_json::from_slice(&sent.chat.http.body).unwrap();
        assert_eq!(body.get("model").and_then(Json::as_str), Some(model));
        match platform {
            HostedPlatform::FireworksAi => assert_eq!(
                body.get("dimensions"),
                Some(&Json::Number(serde_json::Number::from(256_u64)))
            ),
            HostedPlatform::TogetherAi => {
                assert_eq!(
                    body.get("encoding_format").and_then(Json::as_str),
                    Some("float")
                );
                assert_eq!(
                    body.get("provider_option").and_then(Json::as_str),
                    Some("kept")
                );
                assert!(body.get("truncate").is_none());
                assert!(body.get("extra_body").is_none());
            }
            HostedPlatform::NvidiaNim => {
                assert_eq!(body.get("input_type").and_then(Json::as_str), Some("query"));
                assert_eq!(body.get("truncate").and_then(Json::as_str), Some("END"));
            }
            HostedPlatform::Groq | HostedPlatform::Cloudflare | HostedPlatform::Perplexity => {}
        }
    } else {
        assert_eq!(platform, HostedPlatform::Perplexity);
        assert!(matches!(prepared, PreparedRequest::Embedding(_)));
    }
}

#[test]
fn fireworks_embeddings_refuse_and_drop_standard_params_the_model_lacks() {
    let request = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: String::from("nomic-ai/nomic-embed-text-v1.5"),
        request: serde_json::from_str::<EmbeddingRequest>(
            r#"{"model":"client","input":"hi","user":"someone"}"#,
        )
        .unwrap(),
    }));
    let error = Provider::HostedPlatform(HostedPlatform::FireworksAi)
        .prepare(
            &request,
            &deployment("nomic-ai/nomic-embed-text-v1.5", true),
            &catalog(),
        )
        .unwrap_err();
    let OperationError::Parameters {
        source: ParameterError::Unsupported { names, .. },
    } = error
    else {
        panic!("an unsupported parameter error: {error}");
    };
    assert_eq!(names, vec![String::from("user")]);
    let mut dropping = deployment("nomic-ai/nomic-embed-text-v1.5", true);
    dropping.drop_params = Some(DropParams::Flag(true));
    let prepared = Provider::HostedPlatform(HostedPlatform::FireworksAi)
        .prepare(&request, &dropping, &catalog())
        .unwrap();
    let PreparedRequest::HostedPlatform(sent) = prepared else {
        panic!("the fireworks embedding request");
    };
    let body: Object = serde_json::from_slice(&sent.chat.http.body).unwrap();
    assert!(body.get("user").is_none());
}

#[test]
fn together_embeddings_take_the_configured_encoding_format() {
    let request = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: String::from("BAAI/bge-base-en-v1.5"),
        request: serde_json::from_str::<EmbeddingRequest>(r#"{"model":"client","input":"hi"}"#)
            .unwrap(),
    }));
    let mut entry = deployment("BAAI/bge-base-en-v1.5", true);
    Arc::get_mut(entry.regional.as_mut().unwrap())
        .unwrap()
        .hosted
        .embedding_format = Some(String::from("base64"));
    let prepared = Provider::HostedPlatform(HostedPlatform::TogetherAi)
        .prepare(&request, &entry, &catalog())
        .unwrap();
    let PreparedRequest::HostedPlatform(sent) = prepared else {
        panic!("the together embedding request");
    };
    let body: Object = serde_json::from_slice(&sent.chat.http.body).unwrap();
    assert_eq!(
        body.get("encoding_format").and_then(Json::as_str),
        Some("base64")
    );
}

#[rstest]
#[case::fireworks_ai(
    HostedPlatform::FireworksAi,
    "accounts/fireworks/models/llama-v3p1-8b-instruct"
)]
#[case::together_ai(HostedPlatform::TogetherAi, "meta-llama/Llama-3.3-70B-Instruct-Turbo")]
#[case::groq(HostedPlatform::Groq, "llama-3.1-8b-instant")]
#[case::cloudflare(HostedPlatform::Cloudflare, "@cf/meta/llama-3.1-8b-instruct")]
#[case::perplexity(HostedPlatform::Perplexity, "sonar")]
#[case::nvidia_nim(HostedPlatform::NvidiaNim, "nvidia/nemotron-4-340b-instruct")]
fn answer_extras(#[case] platform: HostedPlatform, #[case] model: &str) {
    let provider = Provider::HostedPlatform(platform);
    let prepared = provider
        .prepare(
            &chat(model, false, ""),
            &deployment(model, true),
            &catalog(),
        )
        .unwrap();
    let body = format!(
        r#"{{"id":"x","object":"chat.completion","created":1,"model":"{model}","choices":[{{"index":0,"message":{{"role":"assistant","content":"answer"}},"finish_reason":"stop"}}],"extra_field":true,"usage":{{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2,"citation_tokens":1}}}}"#
    );
    let response = UpstreamResponse {
        status: 200,
        headers: http::HeaderMap::new(),
        body: body.into_bytes(),
    };
    let OperationResult::Chat(ChatCompletion::OpenAi(reply)) = provider
        .decode(&prepared, Upstream::Buffered(response))
        .unwrap()
    else {
        panic!("chat reply")
    };
    assert_eq!(
        reply.extra.get("extra_field"),
        Some(&serde_json::json!(true)),
        "{platform:?}"
    );
    assert_eq!(
        reply.usage.passthrough.get("citation_tokens"),
        Some(&serde_json::json!(1_u64)),
        "{platform:?}"
    );
}

#[test]
fn experimental_perplexity_annotations() {
    let provider = Provider::HostedPlatform(HostedPlatform::Perplexity);
    let prepared = provider
        .prepare(
            &chat("sonar", false, ""),
            &experimental_deployment("sonar"),
            &catalog(),
        )
        .unwrap();
    let response = UpstreamResponse {
        status: 200,
        headers: http::HeaderMap::new(),
        body: br#"{"id":"x","object":"chat.completion","created":1,"model":"sonar","choices":[{"index":0,"message":{"role":"assistant","content":"See [1]."},"finish_reason":"stop"}],"citations":["https://source.example"],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#.to_vec(),
    };
    let OperationResult::Chat(ChatCompletion::OpenAi(reply)) = provider
        .decode(&prepared, Upstream::Buffered(response))
        .unwrap()
    else {
        panic!("Perplexity chat reply")
    };
    assert_eq!(
        reply
            .choices
            .first()
            .unwrap()
            .message
            .annotations
            .as_ref()
            .unwrap()
            .first()
            .unwrap()
            .get("url_citation")
            .and_then(|citation| citation.get("url")),
        Some(&serde_json::json!("https://source.example"))
    );
}

// Usage(**usage) keeps every key the named parameters do not consume, so the experimental usage carries the search fields.
#[test]
fn experimental_perplexity_usage_keeps_search_fields() {
    let provider = Provider::HostedPlatform(HostedPlatform::Perplexity);
    let prepared = provider
        .prepare(
            &chat("sonar", false, ""),
            &experimental_deployment("sonar"),
            &catalog(),
        )
        .unwrap();
    let response = UpstreamResponse {
        status: 200,
        headers: http::HeaderMap::new(),
        body: br#"{"id":"x","object":"chat.completion","created":1,"model":"sonar","choices":[{"index":0,"message":{"role":"assistant","content":"See [1]."},"finish_reason":"stop"}],"citations":["https://source.example"],"usage":{"prompt_tokens":null,"completion_tokens":4,"total_tokens":7,"num_search_queries":1,"search_context_size":"low"}}"#.to_vec(),
    };
    let OperationResult::Chat(ChatCompletion::OpenAi(reply)) = provider
        .decode(&prepared, Upstream::Buffered(response))
        .unwrap()
    else {
        panic!("Perplexity chat reply")
    };
    assert_eq!(reply.usage.prompt_tokens, 0_u64);
    assert_eq!(
        reply.usage.passthrough.get("num_search_queries"),
        Some(&serde_json::json!(1_u64))
    );
    assert_eq!(
        reply.usage.passthrough.get("search_context_size"),
        Some(&serde_json::json!("low"))
    );
    assert_eq!(
        reply.usage.passthrough.get("citation_tokens"),
        Some(&serde_json::json!(5_u64))
    );
}

// Only the experimental handler adds annotations, so a plain read keeps the citations unread.
#[test]
fn a_non_experimental_perplexity_reply_gets_no_annotations() {
    let provider = Provider::HostedPlatform(HostedPlatform::Perplexity);
    let prepared = provider
        .prepare(
            &chat("sonar", false, ""),
            &deployment("sonar", true),
            &catalog(),
        )
        .unwrap();
    let response = UpstreamResponse {
        status: 200,
        headers: http::HeaderMap::new(),
        body: br#"{"id":"x","object":"chat.completion","created":1,"model":"sonar","choices":[{"index":0,"message":{"role":"assistant","content":"See [1]."},"finish_reason":"stop"}],"citations":["https://source.example"],"usage":{"prompt_tokens":3,"completion_tokens":4,"total_tokens":7,"citation_tokens":1}}"#.to_vec(),
    };
    let OperationResult::Chat(ChatCompletion::OpenAi(reply)) = provider
        .decode(&prepared, Upstream::Buffered(response))
        .unwrap()
    else {
        panic!("Perplexity chat reply")
    };
    assert!(reply.choices.first().unwrap().message.annotations.is_none());
    assert_eq!(
        reply.usage.passthrough.get("citation_tokens"),
        Some(&serde_json::json!(1_u64))
    );
}

#[rstest]
#[case::fireworks_ai(
    HostedPlatform::FireworksAi,
    "accounts/fireworks/models/llama-v3p1-8b-instruct"
)]
#[case::together_ai(HostedPlatform::TogetherAi, "meta-llama/Llama-3.3-70B-Instruct-Turbo")]
#[case::groq(HostedPlatform::Groq, "llama-3.1-8b-instant")]
#[case::cloudflare(HostedPlatform::Cloudflare, "@cf/meta/llama-3.1-8b-instruct")]
#[case::perplexity(HostedPlatform::Perplexity, "sonar")]
#[case::nvidia_nim(HostedPlatform::NvidiaNim, "nvidia/nemotron-4-340b-instruct")]
fn a_deployment_without_the_gateway_runtime_stays_unavailable(
    #[case] platform: HostedPlatform,
    #[case] model: &str,
) {
    assert!(
        matches!(
            Provider::HostedPlatform(platform).prepare(
                &chat(model, false, ""),
                &deployment(model, false),
                &catalog()
            ),
            Err(OperationError::UnavailableAdapter { .. })
        ),
        "{platform:?}"
    );
    let request = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: String::from("sonar"),
        request: serde_json::from_str::<EmbeddingRequest>(r#"{"model":"client","input":"hi"}"#)
            .unwrap(),
    }));
    assert!(matches!(
        Provider::HostedPlatform(HostedPlatform::Perplexity).prepare(
            &request,
            &deployment("sonar", false),
            &catalog()
        ),
        Ok(PreparedRequest::Embedding(_))
    ));
}

#[rstest]
#[case::fireworks_ai(
    HostedPlatform::FireworksAi,
    "accounts/fireworks/models/llama-v3p1-8b-instruct"
)]
#[case::together_ai(HostedPlatform::TogetherAi, "meta-llama/Llama-3.3-70B-Instruct-Turbo")]
#[case::groq(HostedPlatform::Groq, "llama-3.1-8b-instant")]
#[case::cloudflare(HostedPlatform::Cloudflare, "@cf/meta/llama-3.1-8b-instruct")]
#[case::perplexity(HostedPlatform::Perplexity, "sonar")]
#[case::nvidia_nim(HostedPlatform::NvidiaNim, "nvidia/nemotron-4-340b-instruct")]
#[tokio::test]
async fn no_openai_value_reaches_a_platform(#[case] platform: HostedPlatform, #[case] model: &str) {
    let environment = BTreeMap::from([
        (
            String::from("OPENAI_API_KEY"),
            String::from("openai-secret"),
        ),
        (
            String::from("OPENAI_ORGANIZATION"),
            String::from("openai-org"),
        ),
        (
            String::from("OPENAI_API_BASE"),
            String::from("https://openai.example/v1"),
        ),
        (String::from("CLOUDFLARE_ACCOUNT_ID"), String::from("acct")),
    ]);
    let (resolved, mut entry) =
        routed_deployment_with_lookup(platform, model, "", None, environment);
    assert_eq!(resolved, Provider::HostedPlatform(platform));
    assert!(
        matches!(
            resolved
                .prepare_with_secrets(&chat(model, false, ""), &mut entry, &catalog())
                .await,
            Err(OperationError::MissingApiKey)
        ),
        "{platform:?}"
    );
}

#[rstest]
#[case::fireworks_ai(
    HostedPlatform::FireworksAi,
    "accounts/fireworks/models/llama-v3p1-8b-instruct"
)]
#[case::together_ai(HostedPlatform::TogetherAi, "meta-llama/Llama-3.3-70B-Instruct-Turbo")]
#[case::groq(HostedPlatform::Groq, "llama-3.1-8b-instant")]
#[case::perplexity(HostedPlatform::Perplexity, "sonar")]
#[case::nvidia_nim(HostedPlatform::NvidiaNim, "nvidia/nemotron-4-340b-instruct")]
fn deployments_without_a_base_reach_the_default_host(
    #[case] platform: HostedPlatform,
    #[case] model: &str,
) {
    let mut entry = deployment(model, true);
    entry.api_base.clear();
    let PreparedRequest::HostedPlatform(sent) = Provider::HostedPlatform(platform)
        .prepare(&chat(model, false, ""), &entry, &catalog())
        .unwrap()
    else {
        panic!("hosted request")
    };
    assert!(
        sent.chat
            .http
            .url
            .as_str()
            .starts_with(platform.endpoint().base.unwrap())
    );
}

#[rstest]
#[case::fireworks(
    HostedPlatform::FireworksAi,
    "accounts/fireworks/models/llama-v3p1-8b-instruct"
)]
#[case::groq(HostedPlatform::Groq, "llama-3.1-8b-instant")]
#[case::together_ai(HostedPlatform::TogetherAi, "meta-llama/Llama-3.3-70B-Instruct-Turbo")]
fn chat_parameter_policy_mapped(#[case] platform: HostedPlatform, #[case] model: &str) {
    let prepared = Provider::HostedPlatform(platform)
        .prepare(
            &chat(model, false, ",\"max_tokens\":64"),
            &deployment(model, true),
            &catalog(),
        )
        .unwrap();
    let PreparedRequest::HostedPlatform(sent) = prepared else {
        panic!("hosted chat request");
    };
    let body: Object = serde_json::from_slice(&sent.chat.http.body).unwrap();
    assert_eq!(
        body.get("max_tokens"),
        Some(&Json::Number(serde_json::Number::from(64_u64)))
    );
}

// base_llm_http_handler names the flag on a buffered call; a custom OpenAI deployment's client pops it and writes only a true one.
#[rstest]
#[case::fireworks_ai(
    HostedPlatform::FireworksAi,
    "accounts/fireworks/models/llama-v3p1-8b-instruct",
    Some(false)
)]
#[case::together_ai(
    HostedPlatform::TogetherAi,
    "meta-llama/Llama-3.3-70B-Instruct-Turbo",
    Some(false)
)]
#[case::groq(HostedPlatform::Groq, "llama-3.1-8b-instant", Some(false))]
#[case::cloudflare(
    HostedPlatform::Cloudflare,
    "@cf/meta/llama-3.1-8b-instruct",
    Some(false)
)]
#[case::perplexity(HostedPlatform::Perplexity, "sonar", None)]
#[case::nvidia_nim(HostedPlatform::NvidiaNim, "nvidia/nemotron-4-340b-instruct", None)]
fn buffered_chat_names_the_stream_flag(
    #[case] platform: HostedPlatform,
    #[case] model: &str,
    #[case] named: Option<bool>,
) {
    let body = prepared_body(platform, model, false, "", &deployment(model, true));
    match named {
        Some(value) => assert_eq!(body.get("stream"), Some(&Json::Bool(value)), "{platform:?}"),
        None => assert!(body.get("stream").is_none(), "{platform:?}"),
    }
}

// The text route's bridge leaves this key only when its client named no stream, and the call it builds then carries none.
#[rstest]
#[case::fireworks_ai(
    HostedPlatform::FireworksAi,
    "accounts/fireworks/models/llama-v3p1-8b-instruct"
)]
#[case::together_ai(HostedPlatform::TogetherAi, "meta-llama/Llama-3.3-70B-Instruct-Turbo")]
#[case::groq(HostedPlatform::Groq, "llama-3.1-8b-instant")]
#[case::cloudflare(HostedPlatform::Cloudflare, "@cf/meta/llama-3.1-8b-instruct")]
#[case::perplexity(HostedPlatform::Perplexity, "sonar")]
#[case::nvidia_nim(HostedPlatform::NvidiaNim, "nvidia/nemotron-4-340b-instruct")]
fn an_absent_text_stream_names_nothing(#[case] platform: HostedPlatform, #[case] model: &str) {
    let extra = format!(",\"{TEXT_COMPLETION_STREAM_ABSENT}\":true");
    let body = prepared_body(platform, model, false, &extra, &deployment(model, true));
    assert!(body.get("stream").is_none(), "{platform:?}");
    assert!(
        body.get(TEXT_COMPLETION_STREAM_ABSENT).is_none(),
        "{platform:?}"
    );
}

// A custom OpenAI deployment pops the flag its client received, so a buffered call writes it only under the experimental handler.
#[rstest]
#[case::perplexity(HostedPlatform::Perplexity, "sonar")]
#[case::nvidia_nim(HostedPlatform::NvidiaNim, "nvidia/nemotron-4-340b-instruct")]
fn the_experimental_handler_names_a_buffered_stream(
    #[case] platform: HostedPlatform,
    #[case] model: &str,
) {
    let body = prepared_body(platform, model, false, "", &experimental_deployment(model));
    assert_eq!(body.get("stream"), Some(&Json::Bool(false)), "{platform:?}");
}

// The capability flags come from the bundled cost map: this Fireworks model is marked as having no function calling.
#[test]
fn a_fireworks_model_without_function_calling_refuses_tools() {
    let model = "accounts/fireworks/models/llama-v3p1-8b-instruct";
    let mut entry = deployment(model, true);
    Arc::get_mut(entry.regional.as_mut().unwrap())
        .unwrap()
        .hosted
        .catalog = BundledCatalog::default().get();
    let error = Provider::HostedPlatform(HostedPlatform::FireworksAi)
        .prepare(
            &chat(
                model,
                false,
                ",\"tools\":[{\"type\":\"function\",\"function\":{\"name\":\"get_weather\"}}]",
            ),
            &entry,
            &catalog(),
        )
        .unwrap_err();
    let OperationError::Parameters {
        source: ParameterError::Unsupported { names, .. },
    } = error
    else {
        panic!("an unsupported parameter error: {error}");
    };
    assert_eq!(names, vec![String::from("tools")]);
}

#[tokio::test]
async fn text_headers() {
    use crate::prepared::tests::text_headers as fixture;

    use super::HostedAnswer;
    let model = "llama-3.1-8b-instant";
    let (provider, entry) =
        routed_deployment(HostedPlatform::Groq, model, "https://groq.example/v1");
    let operation = chat(model, false, "");
    let prepared = fixture::supplied(&operation)
        .scope(async { provider.prepare(&operation, &entry, &catalog()).unwrap() })
        .await;
    let PreparedRequest::HostedPlatform(sent) = prepared else {
        panic!("expected hosted chat")
    };
    fixture::wire(&sent.chat.http.headers, &sent.chat.http.body);
    let HostedAnswer::Chat { request, .. } = sent.answer else {
        panic!("expected chat")
    };
    fixture::private(&request);
}
