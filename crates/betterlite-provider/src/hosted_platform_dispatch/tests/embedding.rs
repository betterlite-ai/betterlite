use betterlite_models::identity::provider_id::ProviderId;
use betterlite_prompts::arguments::json::Object;
use rstest::rstest;

use crate::hosted_platform_dispatch::call::EmbeddingCall;
use crate::hosted_platform_dispatch::embedding::dispatch;

use super::support::{Fixture, headers, secret, secret_text};

fn params(source: &str) -> Object {
    serde_json::from_str(source).expect("the fixture params parse")
}

fn embedding_call(fixture: &Fixture) -> EmbeddingCall {
    EmbeddingCall {
        model: fixture.model.clone(),
        input: fixture.input.clone(),
        optional_params: fixture.optional_params.clone(),
        litellm_params: fixture.litellm_params.clone(),
        api_key: fixture.api_key.clone(),
        api_base: fixture.api_base.clone(),
        headers: fixture.headers.clone(),
        timeout: fixture.timeout.unwrap_or_default(),
        aembedding: fixture.aembedding,
    }
}

// the credential step already ran the key chain, so the arm keeps the call's key, base and params and drops only the headers
#[test]
fn fireworks_embedding_keeps_the_key_base_and_params_and_drops_the_headers() {
    let mut fixture = Fixture::new();
    fixture.api_key = Some(secret("sk-passed"));
    fixture.api_base = Some(String::from("https://fireworks.example.com/v1"));
    fixture.headers = Some(headers(&[("x-scope", "tenant")]));
    fixture.optional_params = params(r#"{"dimensions":256}"#);
    let call = embedding_call(&fixture);
    let resolved = dispatch(ProviderId::FireworksAi, &call)
        .expect("fireworks has an arm of its own")
        .expect("the fireworks arm resolves");
    assert_eq!(resolved.api_base, call.api_base);
    assert_eq!(resolved.optional_params, call.optional_params);
    assert_eq!(resolved.headers, None);
    assert_eq!(
        secret_text(resolved.api_key.as_ref()).as_deref(),
        Some("sk-passed")
    );
}

#[rstest]
#[case::together(ProviderId::TogetherAi)]
#[case::nvidia_nim(ProviderId::NvidiaNim)]
fn together_and_nvidia_nim_embeddings_stay_in_the_openai_branch(#[case] provider: ProviderId) {
    let fixture = Fixture::new();
    let call = embedding_call(&fixture);
    assert!(dispatch(provider, &call).is_none());
}
