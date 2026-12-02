#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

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
    let proxy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(proxy)).unwrap();
    let config = ConfigLoader {
        lookup: BTreeMap::from([(String::from("CLOUDFLARE_ACCOUNT_ID"), String::from("acct"))]),
    }
    .load("model_list: []\n")
    .unwrap();
    Arc::new(RegionalRuntime::new(&config, &client, Arc::new(ModelCatalog::default())).unwrap())
}

fn deployment(model: &str, with_runtime: bool) -> Deployment {
    let json =
        |text: &str| betterlite_models::controls::json_value::JsonValue::Text(String::from(text));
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

fn catalog() -> CatalogCapabilities {
    CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    }
}

fn chat(model: &str, stream: bool, extra: &str) -> OperationRequest {
    let body = format!("{{\"model\":\"client\",\"messages\":[],\"stream\":{stream}{extra}}}");
    let operation = Box::new(ChatOperation {
        model: String::from(model),
        request: ChatRequest::parse(body.as_bytes()).unwrap(),
        control: Default::default(),
    });
    if stream {
        OperationRequest::Stream(operation)
    } else {
        OperationRequest::Chat(operation)
    }
}

fn prepare_chat(stream: bool) {
    for (platform, model) in [
        (
            HostedPlatform::FireworksAi,
            "accounts/fireworks/models/llama-v3p1-8b-instruct",
        ),
        (
            HostedPlatform::TogetherAi,
            "meta-llama/Llama-3.3-70B-Instruct-Turbo",
        ),
        (HostedPlatform::Groq, "llama-3.1-8b-instant"),
        (HostedPlatform::Cloudflare, "@cf/meta/llama-3.1-8b-instruct"),
        (HostedPlatform::Perplexity, "sonar"),
        (HostedPlatform::NvidiaNim, "nvidia/nemotron-4-340b-instruct"),
    ] {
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
    }
}

#[test]
fn routed_chat() {
    prepare_chat(false);
}
#[test]
fn streamed_chat() {
    prepare_chat(true);
}

#[test]
fn chat_parameter_policy() {
    assert!(
        Provider::HostedPlatform(HostedPlatform::Perplexity)
            .prepare(
                &chat("sonar", false, ",\"logprobs\":true"),
                &deployment("sonar", true),
                &catalog()
            )
            .is_err()
    );
}

#[test]
fn routed_embeddings() {
    let request = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: String::from("nvidia/nv-embedqa-e5-v5"),
        request: serde_json::from_str::<EmbeddingRequest>(
            r#"{"model":"client","input":"hi","input_type":"query","truncate":"END"}"#,
        )
        .unwrap(),
    }));
    assert!(matches!(
        Provider::HostedPlatform(HostedPlatform::NvidiaNim)
            .prepare(
                &request,
                &deployment("nvidia/nv-embedqa-e5-v5", true),
                &catalog()
            )
            .unwrap(),
        PreparedRequest::HostedPlatform(_)
    ));
}

#[test]
fn answer_extras() {
    let provider = Provider::HostedPlatform(HostedPlatform::Perplexity);
    let prepared = provider
        .prepare(
            &chat("sonar", false, ""),
            &deployment("sonar", true),
            &catalog(),
        )
        .unwrap();
    let body=br#"{"id":"x","object":"chat.completion","created":1,"model":"sonar","choices":[{"index":0,"message":{"role":"assistant","content":"answer"},"finish_reason":"stop"}],"extra_field":true,"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2,"citation_tokens":1}}"#;
    let response = UpstreamResponse {
        status: 200,
        headers: http::HeaderMap::new(),
        body: body.to_vec(),
    };
    let OperationResult::Chat(ChatCompletion::OpenAi(reply)) = provider
        .decode(&prepared, Upstream::Buffered(response))
        .unwrap()
    else {
        panic!("chat reply")
    };
    assert_eq!(
        reply.extra.get("extra_field"),
        Some(&serde_json::json!(true))
    );
    assert_eq!(
        reply.usage.passthrough.get("citation_tokens"),
        Some(&serde_json::json!(1))
    );
}

#[test]
fn a_deployment_without_the_gateway_runtime_stays_unavailable() {
    assert!(matches!(
        Provider::HostedPlatform(HostedPlatform::Perplexity).prepare(
            &chat("sonar", false, ""),
            &deployment("sonar", false),
            &catalog()
        ),
        Err(OperationError::UnavailableAdapter { .. })
    ));
}

#[test]
fn no_openai_value_reaches_a_platform() {
    let mut entry = deployment("sonar", true);
    entry.api_key = None;
    assert!(matches!(
        Provider::HostedPlatform(HostedPlatform::Perplexity).prepare(
            &chat("sonar", false, ""),
            &entry,
            &catalog()
        ),
        Err(OperationError::MissingApiKey)
    ));
}

#[test]
fn deployments_without_a_base_reach_the_default_host() {
    let mut entry = deployment("sonar", true);
    entry.api_base.clear();
    let PreparedRequest::HostedPlatform(sent) =
        Provider::HostedPlatform(HostedPlatform::Perplexity)
            .prepare(&chat("sonar", false, ""), &entry, &catalog())
            .unwrap()
    else {
        panic!("hosted request")
    };
    assert_eq!(
        sent.chat.http.url.as_str(),
        "https://api.perplexity.ai/chat/completions"
    );
}
