#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::{Config, ProxyTrust};
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::controls::call_params::DropParams;
use betterlite_openai::embedding::EmbeddingRequest;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use http::HeaderMap;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use url::Url;

use crate::operation::{EmbeddingOperation, OperationError, OperationRequest, OperationResult};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::provider::Provider;
use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;

use super::super::gateway::{Call, Regional};

const EMBED: &[u8] = br#"{"model":"emb","input":"hello","dimensions":8}"#;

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
            Arc::new(config().sections.user_url_policy.clone()),
        )
        .expect("the runtime"),
    )
}

fn entry(model: &str) -> Deployment {
    Deployment {
        model: String::from(model),
        api_base: String::from("https://host"),
        endpoint: Url::parse("https://host/v1/embeddings").expect("the endpoint"),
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
        model_id: Some(String::from("dep-embedding")),
    }
}

fn request() -> OperationRequest {
    OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: String::from("emb"),
        request: EmbeddingRequest::parse(EMBED).expect("an embedding request"),
    }))
}

// Each of the five members resolves its key chain and answers an embedding call the route can send.
#[rstest]
#[case::volcengine(Regional::Volcengine, "doubao-embedding", "route-key")]
#[case::dashscope(Regional::Dashscope, "text-embedding-v4", "route-key")]
#[case::qwencloud(Regional::Qwencloud, "text-embedding-v4", "route-key")]
#[case::qwen_ai_platform(Regional::QwenAiPlatform, "text-embedding-v4", "route-key")]
#[case::gigachat(Regional::Gigachat, "EmbeddingsGigaR", "route-key")]
fn embedding_members(#[case] regional: Regional, #[case] model: &str, #[case] key: &str) {
    let entry = entry(model);
    let prepared = Provider::Regional(regional)
        .prepare(&request(), &entry, &catalog())
        .expect("the prepared embedding call");
    let PreparedRequest::Regional(regional_prepared) = prepared else {
        panic!("a regional prepared request");
    };
    let Call::Embedding(call) = &regional_prepared.call else {
        panic!("an embedding call");
    };
    assert_eq!(call.regional, regional);
    assert_eq!(
        call.call
            .api_key
            .as_ref()
            .map(|secret| secret.expose_secret().to_owned()),
        Some(String::from(key))
    );
    assert_eq!(call.call.api_base.as_deref(), Some("https://host"));
    assert!(
        call.call.optional_params.contains_key("dimensions"),
        "{:?}",
        call.call.optional_params
    );
}

// A member with no embedding arm in main.py answers the 501 the adapter gives an unbuilt member.
#[test]
fn a_member_without_an_embedding_arm_answers_unavailable() {
    let entry = entry("cmd-r");
    let error = Provider::Regional(Regional::Tencent)
        .prepare(&request(), &entry, &catalog())
        .expect_err("the unavailable arm");
    assert!(
        matches!(error, OperationError::UnavailableAdapter { .. }),
        "{error:?}"
    );
}

// The call's own drop_params, an explicit false, and litellm_settings.drop_params each decide whether an option is dropped.
#[test]
fn drop_params_reads_the_call_and_the_global_setting() {
    let plain = entry("doubao-embedding");
    assert!(!super::drop_params(&plain));
    let mut disabled = entry("doubao-embedding");
    disabled.drop_params = Some(DropParams::Flag(false));
    assert!(!super::drop_params(&disabled));
    let mut chosen = entry("doubao-embedding");
    chosen.drop_params = Some(DropParams::Flag(true));
    assert!(super::drop_params(&chosen));
    let mut global = entry("doubao-embedding");
    global.global_drop_params = true;
    assert!(super::drop_params(&global));
    let mut both = entry("doubao-embedding");
    both.drop_params = Some(DropParams::Flag(false));
    both.global_drop_params = true;
    assert!(super::drop_params(&both));
}

// The arm's own key is the credential the GigaChat embedding request carries, and an empty one is no credential.
#[test]
fn credentials_reads_the_arm_key_and_skips_an_empty_one() {
    let entry = entry("EmbeddingsGigaR");
    let prepared = Provider::Regional(Regional::Gigachat)
        .prepare(&request(), &entry, &catalog())
        .expect("the prepared embedding call");
    let PreparedRequest::Regional(regional) = prepared else {
        panic!("a regional prepared request");
    };
    let Call::Embedding(gateway) = &regional.call else {
        panic!("an embedding call");
    };
    let mut call = gateway.call.clone();
    assert_eq!(
        super::credentials(&call).map(|key| key.expose_secret().to_owned()),
        Some(String::from("route-key"))
    );
    call.api_key = Some(SecretString::from(""));
    assert!(super::credentials(&call).is_none());
    call.api_key = None;
    assert!(super::credentials(&call).is_none());
}

const REPLY: &str = r#"{"object":"list","data":[{"object":"embedding","embedding":[0.1],"index":0}],"model":"emb","usage":{"prompt_tokens":1,"total_tokens":1}}"#;

// A buffered reply decodes into the route's result, and a status of 400 or more stays the provider's own error.
#[test]
fn an_embedding_reply_decodes_and_a_provider_error_is_not_read_as_one() {
    let entry = entry("doubao-embedding");
    let provider = Provider::Regional(Regional::Volcengine);
    let prepared = provider
        .prepare(&request(), &entry, &catalog())
        .expect("the prepared embedding call");
    let answered = UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: REPLY.as_bytes().to_vec(),
    };
    let OperationResult::Embedding(reply) = provider
        .decode(&prepared, Upstream::Buffered(answered))
        .expect("the decoded reply")
    else {
        panic!("an embedding result");
    };
    assert_eq!(reply.model, "emb");
    assert_eq!(
        serde_json::to_value(&reply.data[0].embedding).expect("the vector text"),
        serde_json::json!([0.1_f64])
    );
    let refused = UpstreamResponse {
        status: 400,
        headers: HeaderMap::new(),
        body: REPLY.as_bytes().to_vec(),
    };
    let error = match provider.decode(&prepared, Upstream::Buffered(refused)) {
        Ok(_answer) => panic!("a provider error"),
        Err(error) => error,
    };
    assert!(
        matches!(error, OperationError::Provider { .. }),
        "{error:?}"
    );
}
