#![cfg(test)]

use rstest::rstest;

use super::Surface;
use super::urls::{UrlRequest, complete_url, region_from_path};
use crate::invoke_primitives::url::InvokeEnvironment;
use betterlite_prompts::arguments::json::Object;

#[rstest]
#[case::openai_invoke_model_id(
    Surface::Invoke,
    "bedrock/openai/invoke/model",
    None,
    "https://bedrock-runtime.us-west-2.amazonaws.com/model/invoke/model/invoke"
)]
#[case::runtime_chat_completions_url(
    Surface::Runtime,
    "bad",
    Some("https://example.test/?chat/completions///"),
    "https://example.test/?chat/completions"
)]
#[case::region_in_path(
    Surface::Runtime,
    "bedrock/chat_completions/eu-west-1/model",
    None,
    "https://bedrock-runtime.eu-west-1.amazonaws.com/openai/v1/chat/completions"
)]
fn url_examples(
    #[case] surface: Surface,
    #[case] model: &str,
    #[case] base: Option<&str>,
    #[case] expected: &str,
) {
    let options = serde_json::from_str("{}").unwrap();
    let actual = complete_url(&UrlRequest {
        surface,
        model,
        api_base: base,
        optional_params: &options,
        stream: false,
        environment: InvokeEnvironment::default(),
    })
    .unwrap();
    assert_eq!(actual, expected);
}

#[rstest]
#[case::missing("{}", Some("eu-west-1"))]
#[case::null(r#"{"aws_region_name":null}"#, Some("eu-west-1"))]
#[case::empty(r#"{"aws_region_name":""}"#, Some(""))]
#[case::explicit(r#"{"aws_region_name":"us-east-1"}"#, Some("us-east-1"))]
fn path_region_preserves_override(#[case] input: &str, #[case] expected: Option<&str>) {
    let options = serde_json::from_str(input).unwrap();
    let copied = region_from_path(&options, "bedrock/eu-west-1/model").unwrap();
    let actual: Option<String> = copied
        .get("aws_region_name")
        .and_then(|raw| serde_json::from_str(raw.get()).unwrap());
    assert_eq!(actual.as_deref(), expected);
    assert_eq!(serde_json::to_string(&options).unwrap(), input);
}

#[rstest]
#[case::alias(
    r#"{"max_tokens":0,"stream":true}"#,
    r#"{"max_completion_tokens":0,"stream":true}"#
)]
#[case::explicit_null(
    r#"{"max_tokens":4,"max_completion_tokens":null}"#,
    r#"{"max_completion_tokens":null}"#
)]
#[case::absent(r#"{"temperature":1}"#, r#"{"temperature":1}"#)]
fn token_alias(#[case] input: &str, #[case] expected: &str) {
    let actual = with_max_completion_tokens(serde_json::from_str(input).unwrap());
    let wanted: ParamMap = serde_json::from_str(expected).unwrap();
    assert_eq!(actual, wanted);
}

mod cases;
mod identity;
mod mapping;
mod metadata;
mod support;

use super::auth::{HeaderInput, validate_environment};
use super::body::{BodyError, TransformMode};
use super::params::with_max_completion_tokens;
use crate::model_routes::{ParamMap, ParamValue};
use betterlite_prompts::media::error::MediaError;
use betterlite_prompts::media_fetch::error::ImageFetchError;
use indexmap::IndexMap;
use secrecy::SecretString;
use std::sync::atomic::Ordering;
use support::{Fetcher, IMAGE, body, mapped};

#[derive(Clone, Copy)]
enum Check {
    Model,
    Url,
    Region,
    Tokens,
    Refused,
    Auth,
    Media,
    Invoke,
    Runtime,
}

#[rstest]
#[case::openai_invoke_model_id(Check::Model)]
#[case::runtime_chat_completions_url(Check::Url)]
#[case::region_in_path(Check::Region)]
#[case::max_completion_tokens(Check::Tokens)]
#[case::refused_options_drop_or_error(Check::Refused)]
#[case::bedrock_openai_auth(Check::Auth)]
#[case::remote_url_inlined(Check::Media)]
#[case::openai_invoke_body(Check::Invoke)]
#[case::runtime_body_and_supported(Check::Runtime)]
#[tokio::test]
async fn openai_invoke_cases(#[case] check: Check) {
    match check {
        Check::Model => cases::model(),
        Check::Url => cases::url(),
        Check::Region => cases::region(),
        Check::Tokens => cases::tokens().await,
        Check::Refused => cases::refused().await,
        Check::Auth => auth_headers(),
        Check::Media => check_media(TransformMode::Sync).await,
        Check::Invoke => cases::invoke().await,
        Check::Runtime => cases::runtime().await,
    }
}

fn url(surface: Surface, model: &str, base: Option<&str>, options: &str, stream: bool) -> String {
    complete_url(&UrlRequest {
        surface,
        model,
        api_base: base,
        optional_params: &serde_json::from_str(options).unwrap(),
        stream,
        environment: InvokeEnvironment::default(),
    })
    .unwrap()
}

fn auth_headers() {
    let caller = IndexMap::from([("Authorization".to_owned(), "caller".to_owned())]);
    let token = SecretString::from("fixture-token");
    let empty = SecretString::from("");
    let input = HeaderInput {
        headers: &caller,
        api_key: Some(&empty),
        configured_bearer: Some(&token),
        policy: None,
        litellm_params: &IndexMap::new(),
    };
    assert_eq!(
        validate_environment(Surface::Runtime, &input)
            .unwrap()
            .get("Authorization")
            .unwrap(),
        "caller"
    );
    let output = validate_environment(
        Surface::Runtime,
        &HeaderInput {
            headers: &caller,
            api_key: None,
            configured_bearer: Some(&token),
            policy: None,
            litellm_params: &IndexMap::new(),
        },
    )
    .unwrap();
    assert_eq!(output.get("Authorization").unwrap(), "Bearer fixture-token");
    assert_eq!(output.get("Content-Type").unwrap(), "application/json");
    assert_eq!(Surface::PROVIDER, "bedrock");
}

async fn check_media(mode: TransformMode) {
    let mut fetcher = Fetcher::default();
    fetcher.data.insert(
        "http://fixture.test/image".to_owned(),
        "data:image/png;base64,eA==".to_owned(),
    );
    let result = body(
        Surface::Runtime,
        mode,
        IMAGE,
        r#"{"stream":true,"aws_session_token":"fixture-secret","future":0}"#,
        &fetcher,
    )
    .await
    .unwrap();
    assert_eq!(
        serde_json::from_str::<Object>(&result).unwrap(),
        serde_json::from_str::<Object>(r#"{"model":"model","messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,eA==","detail":"high"}}]}],"stream":true,"future":0}"#).unwrap()
    );
    let expected = match mode {
        TransformMode::Sync => (1, 0),
        TransformMode::Async => (0, 1),
    };
    assert_eq!(
        (
            fetcher.sequential.load(Ordering::SeqCst),
            fetcher.concurrent.load(Ordering::SeqCst)
        ),
        expected
    );
    let error = body(Surface::Runtime, mode, IMAGE, "{}", &Fetcher::default())
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        BodyError::Media(MediaError::Fetch(ImageFetchError::Disabled { .. }))
    ));
}

#[tokio::test]
async fn bedrock_openai_media_fetch() {
    check_media(TransformMode::Sync).await;
    check_media(TransformMode::Async).await;
}

#[rstest]
#[case::global([true, false, false])]
#[case::local([false, true, false])]
#[tokio::test]
async fn drops_both_refusal_sets(#[case] flags: [bool; 3]) {
    assert_eq!(
        mapped(
            "openai.gpt-5.6",
            r#"{"reasoning_effort":{},"temperature":null}"#,
            "{}",
            flags
        )
        .await
        .unwrap(),
        ParamMap::new()
    );
    assert_eq!(
        mapped(
            "openai.gpt-5.6",
            r#"{"reasoning_effort":"none","temperature":0}"#,
            "{}",
            flags
        )
        .await
        .unwrap()
        .get("reasoning_effort"),
        Some(&ParamValue::Text("none".to_owned()))
    );
}

#[rstest]
#[case::invoke(Surface::Invoke, TransformMode::Sync)]
#[case::runtime(Surface::Runtime, TransformMode::Sync)]
#[case::runtime_async(Surface::Runtime, TransformMode::Async)]
#[tokio::test]
async fn inline_data_never_fetches(#[case] surface: Surface, #[case] mode: TransformMode) {
    let fetcher = Fetcher::default();
    let messages = IMAGE.replace("http://fixture.test/image", "data:image/png;base64,eA==");
    let result = body(surface, mode, &messages, "{}", &fetcher)
        .await
        .unwrap();
    assert!(result.contains("data:image/png;base64,eA=="));
    assert_eq!(fetcher.sequential.load(Ordering::SeqCst), 0);
    assert_eq!(fetcher.concurrent.load(Ordering::SeqCst), 0);
}
