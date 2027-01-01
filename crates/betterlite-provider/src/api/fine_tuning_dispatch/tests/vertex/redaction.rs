#![cfg(test)]

use std::time::{Duration, Instant};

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
#[case::bare_url("%2Fcallback%3Fhttps%3A%2F%2Fuser%3Aprivate-value%40login.example%2F")]
#[case::bare_authority("/callback?//user:private-value@login.example/")]
#[case::bare_fragment("%2Fcallback%23https%3A%2F%2Fuser%3Aprivate-value%40login.example%2F")]
#[case::fragment_ampersand("%2Fcallback%23https%3A%2F%2Fuser%3Aprivate%26value%40login.example%2F")]
#[case::fragment_backslashes(
    "%2Fcallback%23https%3A%5C%5Cuser%3Aprivate%26value%40login.example%2F"
)]
#[case::query_ampersand(
    "%2Fcallback%3Fid%3D1%26next%3Dhttps%3A%2F%2Fuser%3Aprivate-value%26more%40login.example%2F"
)]
#[case::nested_delimiters(
    "%2Fcallback%23https%3A%2F%2Fuser%3Aprivate-value%2526more%253D%2540login.example%2F"
)]
#[case::raw_ampersand("/callback#https://user:private-value&more@login.example/")]
#[case::mixed_ampersand("/callback#https://user:private-value&more%40login.example/")]
#[case::several_ampersands(
    "/callback?next=https://user:private-value&extra&again%2540login.example/"
)]
#[case::mixed_after_parameter(
    "/callback?first=test%26next=https://user:private-value%26more@login.example/"
)]
#[case::encoded_separator("/callback?https://user:private-value=%40login.example/")]
#[case::bare_after_field(
    "%2Fcallback%3Fid%3D1%26https%3A%2F%2Fuser%3Aprivate-value%3D%40login.example%2F"
)]
#[case::encoded_cost_token("%2Fcallback%3Fcost_api_token%3Dprivate-value")]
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
    assert!(!format!("{error:?}").contains("private"));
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
#[case::upper(r#"Bearer AUTHORIZATION_URI="https://login.example/tenant", scope="fine_tuning""#)]
#[case::encoded(
    r#"Bearer AUTHORIZATION%5FURI="https://login.example/tenant", scope="fine_tuning""#
)]
#[case::mixed(r#"Bearer Authorization_Url="https://login.example/tenant", scope="fine_tuning""#)]
#[case::alternate(
    r#"Bearer AUTHORIZATION_ENDPOINT="https://login.example/tenant", scope="fine_tuning""#
)]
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
#[case::bare_email(
    "/errors?next=%2Fcallback%3Fhttps%3A%2F%2Flogin.example%2Fname%40example.test&retry=1"
)]
#[case::nested_email(
    "/errors?next=%2Fcallback%3Fcontinue%3Dhttps%3A%2F%2Flogin.example%2Fname%40example.test&retry=1"
)]
#[case::at_limit("/errors?next=%2525252Fcallback%2525253Fscope%2525253Dfine_tuning&retry=1")]
#[case::metadata("/errors?promptTokenCount=17&retry=1")]
#[case::auth_endpoint("authorization_uri=https://login.example/tenant")]
#[case::auth_path("authorization_uri=https://login.example/tenant/name@example.test")]
#[case::path_email("/errors?next=/callback#https://login.example/one&two@example.test&retry=1")]
#[case::encoded_separator("/callback?https://login.example/name=%40login.example/")]
#[case::plain_email("/callback?https://login.example/path?user=name%40example.test&retry=1")]
#[case::double_slash_email("/callback?https://login.example/path//name%40example.test&retry=1")]
#[case::host("/errors?next=https://login.example&retry=1")]
#[case::empty_fields("/errors?next=https://login.example&&retry=1&retry=2&")]
#[case::separate_url(
    "/errors?next=https://login.example&return=https://other.example/path/name@example.test"
)]
#[case::token_count("/errors?prompt_token_count=17&owner=name@example.test")]
#[case::cost_metrics("/errors?input_cost_per_token=1&cache_read_input_token_cost=2&token_cost=3")]
#[case::actual(
    "/errors?actual_token_cost=1&input_dbu_cost_per_token=2&output_dbu_cost_per_token=3"
)]
#[case::metric_case("/errors?INPUT_COST_PER_TOKEN=1&outputCostPerToken=2&cost_per_token=3")]
#[case::cost_json(r#"{"input_cost_per_token":0.1,"outputCostPerReasoningToken":2,"token_cost":3}"#)]
#[case::scalar("progress=50%25")]
fn vertex_preserves_non_secret_assignments(#[case] text: &str) {
    assert_eq!(masked_content(text.as_bytes()), text.as_bytes());
}

#[rstest]
#[case::upper("API_KEY")]
#[case::suffix("api_key_value")]
#[case::hyphenated_suffix("api-key-value")]
#[case::cost("cost_api_token")]
#[case::cost_suffix("cost_api_token_value")]
#[case::camel_cost("costApiToken")]
#[case::signed_cost("COST-SIGNATURE")]
#[case::cost_password("cost_password")]
#[case::cost_key("COST_API_KEY")]
#[case::fake_threshold("cost_api_token_above_32k_tokens")]
#[case::fake_priority("input_cost_per_audio_token_priority_secret")]
#[case::camel("serviceAccountToken")]
#[case::signature("X-Goog-Signature")]
fn vertex_still_masks_genuine_credentials_in_prose(#[case] name: &str) {
    let text = format!("invalid {name}=private-value&retry=1");
    let expected = format!("invalid {name}=*****&retry=1");
    assert_eq!(masked_content(text.as_bytes()), expected.as_bytes());
}

#[rstest]
#[case::ordinary("input_cost_per_token")]
#[case::audio_priority("input_cost_per_audio_token_priority")]
#[case::audio_camel("inputCostPerAudioTokenPriority")]
#[case::input_32k("input_cost_per_token_above_32k_tokens")]
#[case::input_256k("input_cost_per_token_above_256k_tokens")]
#[case::output_32k("output_cost_per_token_above_32k_tokens")]
#[case::output_256k("output_cost_per_token_above_256k_tokens")]
#[case::read_32k("cache_read_input_token_cost_above_32k_tokens")]
#[case::read_128k("cache_read_input_token_cost_above_128k_tokens")]
#[case::read_256k("cache_read_input_token_cost_above_256k_tokens")]
#[case::write_32k("cache_creation_input_token_cost_above_32k_tokens")]
#[case::write_128k("cache_creation_input_token_cost_above_128k_tokens")]
#[case::write_256k("cache_creation_input_token_cost_above_256k_tokens")]
#[case::hourly("cache_creation_input_token_cost_above_1hr_above_200k_tokens")]
fn vertex_masks_cost_credentials_beside_pricing_fields(#[case] field: &str) {
    let text = format!(
        r#"{{"cost_api_token":"private-value","costApiToken":"private-value","{field}":0.1,"token_cost":2}}"#
    );
    let expected = text.replace("private-value", "REDACTED");
    assert_eq!(masked_content(text.as_bytes()), expected.as_bytes());
}

#[test]
fn vertex_masks_an_encoded_url_without_an_outer_assignment() {
    let text = b"%2Fcallback%3FaccessToken%3Dprivate-value&retry=1";
    assert_eq!(masked_content(text), b"*****&retry=1");
}

#[rstest]
#[case::bare("/callback?https://user:private-value@login.example/")]
#[case::equals("/callback?https://user:private-value=@login.example/")]
#[case::authority("/callback?//user:private-value=@login.example/")]
#[case::encoded_separator("/callback?https://user:private-value=%40login.example/")]
#[case::twice_encoded("/callback?https://user:private-value=%2540login.example/")]
#[case::mixed_delimiters("/callback?https://user:private-value&more=%40login.example/")]
#[case::partial_authority("/callback?https%3A%2F%2Fuser%3Aprivate-value=%40login.example/")]
#[case::last_field("/callback?https://user:private-value&more%40login.example")]
#[case::also_in_value(
    "/callback?https://user:private-value=%40login.example/?to=https://u:p@other.example/"
)]
#[case::also_in_name(
    "/callback?https://user:private-value@login.example/=https://u:p@other.example/"
)]
fn vertex_masks_a_bare_return_url_without_a_query_assignment(#[case] text: &str) {
    assert_eq!(masked_content(text.as_bytes()), b"*****");
}

#[test]
fn vertex_keeps_query_separators_between_masked_callbacks() {
    let text = b"/errors?next=https://user:private&value%40login.example/&&retry=1&next=https://user:private&value@login.example/&retry=2&";
    let expected = b"/errors?next=*****&&retry=1&next=*****&retry=2&";
    assert_eq!(masked_content(text), expected);
}

#[rstest]
#[case::marked(b"\xef\xbb\xbf{\"api_key\":\"private-value\",\"detail\":\"\xff\"}")]
#[case::padded(b" \xef\xbb\xbf\xef\xbb\xbf{\"api_key\":\"private-value\",\"detail\":\"\xff\"}")]
#[case::truncated(b"\xef\xbb\xbf \n\xef\xbb\xbf{\"api_key\":\"private-value\",\"detail\":\"\xff")]
#[case::spaced_marks(b"\xef\xbb\xbf \n\xef\xbb\xbf{\"api_key\":\"private-value\"}")]
#[case::nonbreaking(b"\xef\xbb\xbf\xc2\xa0{\"api_key\":\"private-value\",\"detail\":\"\xff\"}")]
#[case::unicode_space(b"\xe2\x80\x83\xef\xbb\xbf\xc2\xa0\xef\xbb\xbf[{\"api_key\":\"private-value\",\"detail\":\"\xff\"}]")]
#[case::unicode_only(b"\xe3\x80\x80{\"api_key\":\"private-value\",\"detail\":\"\xff\"}")]
fn vertex_masks_invalid_bom_json(#[case] body: &[u8]) {
    assert_eq!(masked_content(body), b"REDACTED");
}

#[test]
fn vertex_keeps_the_prefix_of_non_secret_binary_content() {
    let text = b"\xef\xbb\xbf\xc2\xa0unavailable \xff";
    assert_eq!(masked_content(text), text);
}

#[rstest]
#[case::decoded_slash(b"/callback#https://user:private&part%2Fx&more@login.example/")]
#[case::decoded_backslash(b"/callback#https://user:private&part%5Cx&more@login.example/")]
#[case::decoded_query(b"/callback#https://user:private&part%3Fx&more@login.example/")]
#[case::decoded_at_sign(b"/callback#https://user:private&part%40x&more@login.example/")]
fn vertex_keeps_masking_a_password_with_a_decoded_boundary_between_ampersands(#[case] text: &[u8]) {
    let masked = String::from_utf8(masked_content(text)).unwrap();
    for leaked in ["private", "part", "more"] {
        assert!(!masked.contains(leaked), "{leaked} leaked in {masked}");
    }
}

#[test]
fn vertex_keeps_independently_encoded_fields() {
    let text = b"/errors?next=https%3A%2F%2Flogin.example&owner=alice%40example.org&retry=1";
    assert_eq!(masked_content(text), text);
}

#[test]
fn vertex_scans_repeated_backslash_fields_once() {
    let text = format!("/errors?{}", r"next=\\host&".repeat(100_000));
    let started = Instant::now();
    let masked = masked_content(text.as_bytes());
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(masked, text.as_bytes());
}
