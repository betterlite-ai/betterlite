#![cfg(test)]

use super::{ImageEditSendRequest, ImageFile, ImageParams, edit_request};
use crate::api::image_routes::operations::tests::{loaded, recorded};
use betterlite_openai::api::image_contracts::records::ImageHeaders;
use rstest::rstest;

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
        api_key: deployment.api_key.as_ref(),
        api_base: Some(&deployment.api_base),
        custom_llm_provider: "openai",
        client: None,
        asynchronous: true,
    };
    let outbound = edit_request(deployment, &request).unwrap();
    let header = outbound.headers.get(name).unwrap();
    assert!(header.is_sensitive());
    assert_eq!(header.to_str().unwrap(), value);
    assert!(!format!("{outbound:?}").contains(value));
}
