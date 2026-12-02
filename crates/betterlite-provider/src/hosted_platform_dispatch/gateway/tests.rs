#![cfg(test)]

use std::sync::Arc;
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::embedding::EmbeddingRequest;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use rstest::rstest;
use secrecy::SecretString;
use url::Url;

use crate::azure_dispatch::call::Composition;
use crate::operation::{
    ChatCompletion, ChatOperation, EmbeddingOperation, OperationError, OperationRequest,
    OperationResult,
};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::provider::{Adapter as _, Provider};
use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;

use super::HostedPlatform;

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
    let policy =
        ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).expect("the proxy policy");
    let client = ProxiedClient::outbound(&Arc::new(policy)).expect("the client");
    let config = ConfigLoader {
        lookup: BTreeMap::from([(
            String::from("CLOUDFLARE_ACCOUNT_ID"),
            String::from("account-123"),
        )]),
    }
    .load("model_list: []\n")
    .expect("the config");
    Arc::new(
        RegionalRuntime::new(&config, &client, Arc::new(ModelCatalog::default()))
            .expect("the regional runtime"),
    )
}

fn deployment(model: &str, with_runtime: bool) -> Deployment {
    Deployment {
        model: String::from(model),
        api_base: String::from("https://host/v1"),
        endpoint: Url::parse("https://unused/v1/chat/completions").expect("the endpoint"),
        api_key: Some(SecretString::from("hosted-key")),
        authorization: None,
        organization: None,
        timeout: Duration::from_secs(30),
        max_retries: None,
        drop_params: None,
        additional_drop_params: Vec::new(),
        global_drop_params: false,
        provider_affinity_header: None,
        anthropic: None,
        regional: with_runtime.then(runtime),
        self_hosted: None,
        model_id: None,
    }
}

fn catalog() -> CatalogCapabilities {
    CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    }
}

fn chat(model: &str, stream: bool, extra: &str) -> OperationRequest {
    let body = format!(
        "{{\"model\":\"client-model\",\"messages\":[{{\"role\":\"user\",\"content\":\"hi\"}}]{extra}}}"
    );
    let operation = Box::new(ChatOperation {
        model: String::from(model),
        request: ChatRequest::parse(body.as_bytes()).expect("the chat request"),
        control: Default::default(),
    });
    if stream {
        OperationRequest::Stream(operation)
    } else {
        OperationRequest::Chat(operation)
    }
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
fn routed_chat(#[case] platform: HostedPlatform, #[case] model: &str) {
    let deployment = deployment(model, true);
    let request = chat(model, false, "");
    let prepared = Provider::HostedPlatform(platform)
        .prepare(&request, &deployment, &catalog())
        .expect("the hosted chat prepares");
    let PreparedRequest::HostedPlatform(sent) = prepared else {
        panic!("the hosted request");
    };
    assert!(sent.chat.http.url.path().ends_with("/chat/completions"));
    assert_eq!(sent.model, model);
    assert!(sent.chat.http.headers.contains_key("authorization"));
    let body: serde_json::Value = serde_json::from_slice(&sent.chat.http.body).expect("the body");
    assert_eq!(
        body.get("model").and_then(serde_json::Value::as_str),
        Some(model)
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
fn streamed_chat(#[case] platform: HostedPlatform, #[case] model: &str) {
    let deployment = deployment(model, true);
    let prepared = Provider::HostedPlatform(platform)
        .prepare(
            &chat(model, true, ",\"stream\":true"),
            &deployment,
            &catalog(),
        )
        .expect("the hosted stream prepares");
    let PreparedRequest::HostedPlatform(sent) = prepared else {
        panic!("the hosted request");
    };
    assert!(sent.stream);
    let body: serde_json::Value = serde_json::from_slice(&sent.chat.http.body).expect("the body");
    assert_eq!(body.get("stream"), Some(&serde_json::Value::Bool(true)));
}

#[test]
fn chat_parameter_policy() {
    let deployment = deployment("nvidia/nemotron-4-340b-instruct", true);
    let prepared = Provider::HostedPlatform(HostedPlatform::NvidiaNim)
        .prepare(
            &chat(&deployment.model, false, ",\"max_completion_tokens\":64"),
            &deployment,
            &catalog(),
        )
        .expect("the NVIDIA token limit");
    let PreparedRequest::HostedPlatform(sent) = prepared else {
        panic!("the hosted request");
    };
    let body: serde_json::Value = serde_json::from_slice(&sent.chat.http.body).expect("the body");
    assert_eq!(body.get("max_tokens"), Some(&serde_json::json!(64)));
    assert!(body.get("max_completion_tokens").is_none());
    let refused = Provider::HostedPlatform(HostedPlatform::Perplexity).prepare(
        &chat("sonar", false, ",\"unsupported_hosted_parameter\":1"),
        &deployment("sonar", true),
        &catalog(),
    );
    assert!(matches!(refused, Err(OperationError::Parameters { .. })));
}

#[test]
fn routed_embeddings() {
    for (platform, model) in [
        (
            HostedPlatform::FireworksAi,
            "nomic-ai/nomic-embed-text-v1.5",
        ),
        (HostedPlatform::TogetherAi, "BAAI/bge-base-en-v1.5"),
        (HostedPlatform::NvidiaNim, "nvidia/nv-embedqa-e5-v5"),
        (HostedPlatform::Perplexity, "pplx-embed-v1-0.6b"),
    ] {
        let deployed = deployment(model, true);
        let body = if platform == HostedPlatform::NvidiaNim {
            r#"{"model":"client-model","input":"hi","input_type":"query","truncate":"END"}"#
        } else {
            r#"{"model":"client-model","input":"hi"}"#
        };
        let request = OperationRequest::Embedding(Box::new(EmbeddingOperation {
            model: String::from(model),
            request: serde_json::from_str::<EmbeddingRequest>(body).expect("the embedding request"),
        }));
        let prepared = Provider::HostedPlatform(platform)
            .prepare(&request, &deployed, &catalog())
            .expect("the hosted embedding prepares");
        assert!(matches!(
            prepared,
            PreparedRequest::HostedPlatform(_) | PreparedRequest::Embedding(_)
        ));
    }
}

#[test]
fn answer_extras() {
    let deployment = deployment("sonar", true);
    let provider = Provider::HostedPlatform(HostedPlatform::Perplexity);
    let prepared = provider
        .prepare(&chat("sonar", false, ""), &deployment, &catalog())
        .expect("the Perplexity chat prepares");
    let response = UpstreamResponse {
        status: 200,
        headers: http::HeaderMap::new(),
        body: br#"{"id":"reply","object":"chat.completion","created":1,"model":"sonar","choices":[{"index":0,"message":{"role":"assistant","content":"answer [1]"},"finish_reason":"stop"}],"citations":["https://example.test"],"search_results":[{"title":"source"}],"usage":{"prompt_tokens":2,"completion_tokens":2,"total_tokens":4,"citation_tokens":1,"reasoning_tokens":1}}"#.to_vec(),
    };
    let OperationResult::Chat(ChatCompletion::OpenAi(reply)) = provider
        .decode(&prepared, Upstream::Buffered(response))
        .expect("the decoded Perplexity answer")
    else {
        panic!("the OpenAI chat reply");
    };
    assert_eq!(
        reply.extra.get("citations"),
        Some(&serde_json::json!(["https://example.test"]))
    );
    assert_eq!(
        reply.usage.passthrough.get("citation_tokens"),
        Some(&serde_json::json!(1))
    );
    assert_eq!(
        reply
            .usage
            .completion_tokens_details
            .as_ref()
            .and_then(|details| details.get("reasoning_tokens"))
            .copied()
            .flatten(),
        Some(1)
    );
}

#[test]
fn a_deployment_without_the_gateway_runtime_stays_unavailable() {
    let request = chat("sonar", false, "");
    let refused = Provider::HostedPlatform(HostedPlatform::Perplexity).prepare(
        &request,
        &deployment("sonar", false),
        &catalog(),
    );
    assert!(
        matches!(refused, Err(OperationError::UnavailableAdapter { provider }) if provider == "perplexity")
    );
}

#[test]
fn no_openai_value_reaches_a_platform() {
    let mut deployment = deployment("sonar", true);
    deployment.api_key = None;
    let refused = Provider::HostedPlatform(HostedPlatform::Perplexity).prepare(
        &chat("sonar", false, ""),
        &deployment,
        &catalog(),
    );
    assert!(matches!(refused, Err(OperationError::MissingApiKey)));
}

#[test]
fn deployments_without_a_base_reach_the_default_host() {
    let mut deployment = deployment("sonar", true);
    deployment.api_base.clear();
    let prepared = Provider::HostedPlatform(HostedPlatform::Perplexity)
        .prepare(&chat("sonar", false, ""), &deployment, &catalog())
        .expect("the default Perplexity host");
    let PreparedRequest::HostedPlatform(sent) = prepared else {
        panic!("the hosted request");
    };
    assert_eq!(
        sent.chat.http.url.as_str(),
        "https://api.perplexity.ai/chat/completions"
    );
}
