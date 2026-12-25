use betterlite_models::identity::provider_id::ProviderId;
use rstest::rstest;

use crate::provider::credentials::{Passed, Purpose};
use crate::regional_host_dispatch::error::DispatchError;
use crate::regional_host_dispatch::gateway::Regional;

use super::embedding::call_for;
use super::support::{EmbeddingFixture, headers, resolved, secret};

const DASHSCOPE_MESSAGE: &str = "Missing API key for DashScope. Set DASHSCOPE_API_KEY environment variable or pass api_key parameter.";

// the credential step reads get_llm_provider's DASHSCOPE_API_KEY right after the passed key, ahead of litellm.api_key
#[rstest]
#[case::request_key(
    Some("sk-request"),
    Some("sk-global"),
    Some("sk-dashscope"),
    Some("sk-request")
)]
#[case::global_key(None, Some("sk-global"), None, Some("sk-global"))]
#[case::dashscope_env(None, None, Some("sk-dashscope"), Some("sk-dashscope"))]
#[case::dashscope_env_beats_the_global_key(
    None,
    Some("sk-global"),
    Some("sk-dashscope"),
    Some("sk-dashscope")
)]
#[tokio::test]
async fn dashscope_key_chain(
    #[case] request_key: Option<&str>,
    #[case] global_key: Option<&str>,
    #[case] dashscope_key: Option<&str>,
    #[case] expected: Option<&str>,
) {
    let mut fixture = EmbeddingFixture::baseline();
    fixture.api_key = request_key.map(secret);
    fixture.settings.api_key = global_key.map(secret);
    let passed = Passed {
        api_key: fixture.api_key.as_ref(),
        api_base: None,
    };
    let variables = [("DASHSCOPE_API_KEY", dashscope_key)];
    let (key, base) = resolved(
        Regional::Dashscope,
        Purpose::Embedding,
        passed,
        &fixture.settings,
        &variables,
    )
    .await;
    assert_eq!(key, expected.map(str::to_owned));
    assert!(base.is_none());
}

#[test]
fn dashscope_without_a_key_names_only_dashscope() {
    let mut fixture = EmbeddingFixture::baseline();
    // the arm reads no section key, since the credential step already ran the chain
    fixture.settings.api_key = Some(secret("sk-global"));
    let outcome = call_for(ProviderId::Dashscope, &fixture);
    assert!(matches!(
        outcome,
        Err(DispatchError::MissingKey {
            message: DASHSCOPE_MESSAGE
        })
    ));
}

// the family arms read extra_headers rather than the request headers, and carry no litellm_params
#[test]
fn dashscope_passes_extra_headers_and_an_empty_litellm_params() {
    let mut fixture = EmbeddingFixture::baseline();
    fixture.api_key = Some(secret("sk-request"));
    fixture.extra_headers = Some(headers(&[("x-scope", "tenant")]));
    let call = call_for(ProviderId::Dashscope, &fixture).expect("the arm answers");
    assert_eq!(call.headers, Some(headers(&[("x-scope", "tenant")])));
    assert!(call.litellm_params.is_empty());
}

#[test]
fn dashscope_without_extra_headers_passes_an_empty_map() {
    let mut fixture = EmbeddingFixture::baseline();
    fixture.api_key = Some(secret("sk-request"));
    let call = call_for(ProviderId::Dashscope, &fixture).expect("the arm answers");
    assert_eq!(call.headers, Some(headers(&[])));
}
