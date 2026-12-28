use betterlite_models::identity::provider_id::ProviderId;
use betterlite_prompts::arguments::json::Json;
use rstest::rstest;
use secrecy::ExposeSecret as _;

use super::embedding::call_for;
use super::support::{EmbeddingFixture, headers, secret};

// prepare is sync, so the arm keeps the passed key as it came and execute runs the key chain through the live reader
#[rstest]
#[case::passed_key(Some("sk-request"), Some("sk-request"))]
#[case::no_passed_key(None, None)]
fn gigachat_embedding_passes_the_passed_key_through(
    #[case] passed: Option<&str>,
    #[case] expected: Option<&str>,
) {
    let mut fixture = EmbeddingFixture::baseline();
    fixture.api_key = passed.map(secret);
    fixture.settings.api_key = Some(secret("sk-global"));
    fixture.settings.gigachat_key = Some(secret("sk-section"));
    let call = call_for(ProviderId::Gigachat, &fixture).expect("the arm answers");
    assert_eq!(
        call.api_key
            .as_ref()
            .map(|key| key.expose_secret().to_owned()),
        expected.map(str::to_owned)
    );
}

#[test]
fn gigachat_embedding_drops_the_headers_and_carries_only_ssl_verify() {
    let mut fixture = EmbeddingFixture::baseline();
    fixture.extra_headers = Some(headers(&[("x-scope", "tenant")]));
    fixture.api_base = Some(String::from("https://gigachat.example/v1"));
    let call = call_for(ProviderId::Gigachat, &fixture).expect("the arm answers");
    assert_eq!(call.headers, None);
    assert_eq!(call.api_base, fixture.api_base);
    assert_eq!(call.litellm_params.len(), 1_usize);
    assert_eq!(call.litellm_params.get("ssl_verify"), Some(&Json::Null));
}

#[rstest]
#[case::absent(None, Json::Null)]
#[case::enabled(Some(true), Json::Bool(true))]
#[case::disabled(Some(false), Json::Bool(false))]
fn gigachat_embedding_carries_the_request_ssl_verify(
    #[case] ssl_verify: Option<bool>,
    #[case] expected: Json,
) {
    let mut fixture = EmbeddingFixture::baseline();
    fixture.ssl_verify = ssl_verify;
    let call = call_for(ProviderId::Gigachat, &fixture).expect("the arm answers");
    assert_eq!(call.litellm_params.get("ssl_verify"), Some(&expected));
}
