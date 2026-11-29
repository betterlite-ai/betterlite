#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::{Config, ProxyTrust};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::controls::call_params::DropParams;
use betterlite_openai::embedding::EmbeddingRequest;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use rstest::rstest;
use secrecy::SecretString;
use url::Url;

use crate::operation::{EmbeddingOperation, OperationError, OperationRequest};
use crate::prepared::PreparedRequest;
use crate::prepared::deployment::Deployment;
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
        RegionalRuntime::new(&config(), &client(), Arc::new(ModelCatalog::default()))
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
        call.call.api_key.as_ref().map(|secret| {
            use secrecy::ExposeSecret as _;
            secret.expose_secret().to_owned()
        }),
        Some(String::from(key))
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
