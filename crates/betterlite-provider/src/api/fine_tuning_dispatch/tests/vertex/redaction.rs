#![cfg(test)]

use betterlite_http::proxy::UpstreamResponse;
use http::header::{HeaderMap, HeaderValue};
use rstest::rstest;

use crate::api::fine_tuning_dispatch::error::{
    FineTuningDispatchError, ResponseOrigin, WireResponse,
};
use crate::api::fine_tuning_dispatch::provider_error::{masked_content, provider_error};

#[rstest]
#[case::encoded("%2Fcallback%3FaccessToken%3Dprivate-value")]
#[case::userinfo("https%3A%2F%2Fuser%3Aprivate-value%40login.example%2F")]
#[case::plain_userinfo("https://user:private-value@login.example/")]
#[case::nested_userinfo("/callback?continue=https://user:private-value@login.example/")]
#[case::encoded_nested_userinfo(
    "%2Fcallback%3Fid%3D1%26continue%3Dhttps%253A%252F%252Fuser%253Aprivate-value%2540login.example%252F"
)]
#[case::encoded_name("%2Fcallback%3Faccess%2554oken%3Dprivate-value")]
#[case::later_parameter("%2Fcallback%3Fcode%3D1%26sig%3Dprivate-value")]
#[case::lowercase("%2fcallback%3fidToken%3dprivate-value")]
#[case::tab("%2Fcallback%3Fs%09ig%3Dprivate-value")]
#[case::twice("%252Fcallback%253FbearerToken%253Dprivate-value")]
#[case::over_limit("%252525252Fcallback%252525253FidToken%252525253Dprivate-value")]
fn vertex_masks_encoded_redirect_values_in_the_dispatch_error(#[case] next: &str) {
    let location = format!("/errors?next={next}&retry=1");
    let mut headers = HeaderMap::new();
    headers.insert("location", HeaderValue::from_str(&location).unwrap());
    let response = UpstreamResponse {
        status: 401,
        body: location.into_bytes(),
        headers,
    };
    let error = provider_error(&response, ResponseOrigin::Sdk, WireResponse::default());
    assert!(!format!("{error:?}").contains("private-value"));
    let FineTuningDispatchError::Provider {
        headers: masked,
        wire,
        ..
    } = error
    else {
        panic!("the SDK error should retain its response");
    };
    let expected = "/errors?next=*****&retry=1";
    assert_eq!(masked.get("location").map(String::as_str), Some(expected));
    assert_eq!(wire.bytes, expected.as_bytes());
}

#[rstest]
#[case::endpoint(r#"Bearer authorization_uri="https://login.example/tenant", scope="fine_tuning""#)]
#[case::other_order(
    r#"Bearer scope="fine_tuning", authorization_uri="https://login.example/tenant""#
)]
#[case::error(r#"Bearer error="invalid_token", error_description="expired""#)]
fn vertex_sdk_401_preserves_the_authentication_challenge(#[case] challenge: &str) {
    let mut headers = HeaderMap::new();
    headers.insert(
        "www-authenticate",
        HeaderValue::from_str(challenge).unwrap(),
    );
    let response = UpstreamResponse {
        status: 401,
        body: Vec::new(),
        headers,
    };
    let error = provider_error(&response, ResponseOrigin::Sdk, WireResponse::default());
    let FineTuningDispatchError::Provider {
        headers: captured,
        status,
        ..
    } = error
    else {
        panic!("expected an SDK error with the authentication challenge");
    };
    assert_eq!(status, 401);
    assert_eq!(
        captured.get("www-authenticate").map(String::as_str),
        Some(challenge)
    );
}

#[rstest]
#[case::nested_safe("/errors?next=%2Fcallback%3Fscope%3Dfine_tuning&retry=1")]
#[case::encoded_email("/errors?next=https%3A%2F%2Flogin.example%2Fname%40example.test&retry=1")]
#[case::nested_email(
    "/errors?next=%2Fcallback%3Fcontinue%3Dhttps%3A%2F%2Flogin.example%2Fname%40example.test&retry=1"
)]
#[case::at_limit("/errors?next=%2525252Fcallback%2525253Fscope%2525253Dfine_tuning&retry=1")]
#[case::metadata("/errors?promptTokenCount=17&retry=1")]
#[case::auth_endpoint("authorization_uri=https://login.example/tenant")]
#[case::token_count("/errors?prompt_token_count=17&owner=name@example.test")]
#[case::scalar("progress=50%25")]
fn vertex_preserves_non_secret_assignments(#[case] text: &str) {
    assert_eq!(masked_content(text.as_bytes()), text.as_bytes());
}

#[rstest]
#[case::upper("API_KEY")]
#[case::suffix("api_key_value")]
#[case::hyphenated_suffix("api-key-value")]
#[case::camel("serviceAccountToken")]
#[case::signature("X-Goog-Signature")]
fn vertex_still_masks_genuine_credentials_in_prose(#[case] name: &str) {
    let text = format!("invalid {name}=private-value&retry=1");
    let expected = format!("invalid {name}=*****&retry=1");
    assert_eq!(masked_content(text.as_bytes()), expected.as_bytes());
}

#[test]
fn vertex_masks_an_encoded_url_without_an_outer_assignment() {
    let text = b"%2Fcallback%3FaccessToken%3Dprivate-value&retry=1";
    assert_eq!(masked_content(text), b"*****&retry=1");
}

#[rstest]
#[case::marked(b"\xef\xbb\xbf{\"api_key\":\"private-value\",\"detail\":\"\xff\"}")]
#[case::padded(b" \xef\xbb\xbf\xef\xbb\xbf{\"api_key\":\"private-value\",\"detail\":\"\xff\"}")]
#[case::truncated(b"\xef\xbb\xbf \n\xef\xbb\xbf{\"api_key\":\"private-value\",\"detail\":\"\xff")]
#[case::spaced_marks(b"\xef\xbb\xbf \n\xef\xbb\xbf{\"api_key\":\"private-value\"}")]
fn vertex_masks_invalid_bom_json(#[case] body: &[u8]) {
    assert_eq!(masked_content(body), b"REDACTED");
}
