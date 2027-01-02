#![cfg(test)]

use super::{ImageEditSendRequest, ImageFile, ImageParams, edit_request};
use crate::api::image_routes::operations::tests::{loaded, recorded};
use crate::api::image_routes::transport::{EditUsage, decode_generation_error};
use betterlite_models::decisions::Json;
use betterlite_openai::api::image_contracts::records::ImageHeaders;
use rstest::rstest;
use secrecy::ExposeSecret;
use serde_json::Number;
use std::fs;
use std::path::PathBuf;

#[rstest]
fn replays_the_image_provider_response_corpus(
    #[files("fuzz/corpus/image_routes/*")] path: PathBuf,
) {
    let bytes = fs::read(&path).unwrap();
    let usage = serde_json::from_slice::<EditUsage>(&bytes).map(|reply| reply.usage);
    let error = decode_generation_error(&bytes);
    match path.file_name().unwrap().as_encoded_bytes() {
        b"edit-usage.json" => {
            let fields = usage.unwrap().unwrap();
            assert_eq!(fields["total_tokens"], Json::Number(Number::from(12_u8)));
            let details: Json =
                serde_json::from_str(r#"{"image_tokens":2,"text_tokens":3}"#).unwrap();
            assert_eq!(fields["input_tokens_details"], details);
        }
        b"edit-no-usage.json" | b"edit-null-usage.json" => assert_eq!(usage.unwrap(), None),
        b"edit-empty-usage.json" => assert_eq!(usage.unwrap(), Some(ImageParams::new())),
        b"edit-wrong-usage.json" | b"edit-duplicate-usage.json" => {
            usage.unwrap_err();
        }
        b"edit-truncated-usage.json" => {
            assert!(usage.unwrap_err().is_eof());
            assert_eq!(error, None);
        }
        b"generation-error.json" | b"generation-flat-error.json" => {
            let body = error.unwrap();
            assert_eq!(body.message.as_deref(), Some("unsupported size"));
            assert_eq!(body.kind.as_deref(), Some("invalid_request_error"));
            assert_eq!(body.param.as_deref(), Some("size"));
            assert_eq!(body.code.as_deref(), Some("invalid_size"));
            assert_eq!(body.error, None);
        }
        _ => drop((usage, error)),
    }
}

#[rstest]
#[case::authorization("Authorization", "Custom edit-auth")]
#[case::access("X-Access-Token", "edit-token")]
#[case::subscription("Ocp-Apim-Subscription-Key", "edit-subscription")]
fn edit_credentials_are_sensitive_before_the_transport_sees_them(
    #[case] name: &str,
    #[case] value: &str,
) {
    let config = loaded(
        "openai/gpt-image-1",
        Some("https://images.example"),
        Some("default-key"),
    );
    let (calls, _reader) = recorded(&config, &[]);
    let deployment = calls.executor.deployments.first().unwrap();
    let headers = ImageHeaders::from([(name.to_owned(), value.to_owned())]);
    let request = ImageEditSendRequest {
        model: "gpt-image-1",
        prompt: Some("paint"),
        images: &[ImageFile {
            filename: Some("paint.png".to_owned()),
            content: vec![1],
            content_type: None,
        }],
        mask: None,
        optional_params: &ImageParams::new(),
        litellm_params: &ImageParams::new(),
        extra_headers: Some(&headers),
        extra_body: None,
        timeout: None,
        api_key: deployment.api_key.as_ref().map(ExposeSecret::expose_secret),
        api_base: Some(&deployment.api_base),
        custom_llm_provider: "openai",
        client: None,
        asynchronous: true,
    };
    let (outbound, _data) = edit_request(deployment, &request).unwrap();
    let header = outbound.headers.get(name).unwrap();
    assert!(header.is_sensitive());
    assert_eq!(header.to_str().unwrap(), value);
    assert!(!format!("{outbound:?}").contains(value));
}
