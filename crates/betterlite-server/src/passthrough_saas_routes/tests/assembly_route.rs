use axum::http::StatusCode;
use rstest::rstest;

use super::support::{
    CredentialCall, FACTORY_BODY, TEST_KEY, TestDeps, call, error_message, header_text, request,
    request_without_cached_body, text,
};

const DEFAULT_BASE: &str = "https://api.assemblyai.com";
const EU_BASE: &str = "https://api.eu.assemblyai.com";

#[tokio::test]
async fn assembly_route_targets_the_default_base_for_a_foreign_request_host() {
    let deps = TestDeps::default();
    let app = deps.app();
    let (status, body) = call(
        &app,
        request(
            "GET",
            "/assemblyai/v1/transcripts",
            None,
            b"",
            Some("proxy.example:4000"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(text(&body), FACTORY_BODY);
    let calls = deps.routes.calls();
    assert_eq!(calls.len(), 1);
    let recorded = &calls[0];
    assert_eq!(recorded.endpoint, "v1/transcripts");
    assert_eq!(recorded.target, format!("{DEFAULT_BASE}/v1/transcripts"));
    assert_eq!(recorded.custom_llm_provider, None);
    assert_eq!(recorded.is_streaming_request, Some(false));
    assert_eq!(
        header_text(&recorded.headers, "authorization"),
        Some(TEST_KEY.to_owned())
    );
    assert_eq!(
        *deps.credentials.calls(),
        vec![CredentialCall {
            provider: "assemblyai".to_owned(),
            region: None,
        }]
    );
}

#[tokio::test]
async fn assembly_route_targets_the_eu_base_for_the_eu_request_host() {
    let deps = TestDeps::default();
    let app = deps.app();
    let (status, _) = call(
        &app,
        request(
            "POST",
            "/eu.assemblyai/v2/transcript",
            Some("application/json"),
            br#"{"stream": true}"#,
            Some("eu.assemblyai.com:443"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let calls = deps.routes.calls();
    let recorded = &calls[0];
    assert_eq!(recorded.target, format!("{EU_BASE}/v2/transcript"));
    assert_eq!(recorded.is_streaming_request, Some(true));
    assert_eq!(
        *deps.credentials.calls(),
        vec![CredentialCall {
            provider: "assemblyai".to_owned(),
            region: Some("eu".to_owned()),
        }]
    );
}

#[tokio::test]
async fn assembly_route_uses_the_request_host_even_on_the_eu_path() {
    let deps = TestDeps::default();
    let app = deps.app();
    let (status, _) = call(
        &app,
        request(
            "GET",
            "/eu.assemblyai/v1/transcripts",
            None,
            b"",
            Some("proxy.example"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let calls = deps.routes.calls();
    assert_eq!(calls[0].target, format!("{DEFAULT_BASE}/v1/transcripts"));
    assert_eq!(deps.credentials.calls()[0].region, None);
}

#[tokio::test]
async fn assembly_route_reads_the_region_from_the_host_on_the_us_path() {
    let deps = TestDeps::default();
    let app = deps.app();
    let (status, _) = call(
        &app,
        request(
            "GET",
            "/assemblyai/v1/transcripts",
            None,
            b"",
            Some("eu.assemblyai.com"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let calls = deps.routes.calls();
    assert_eq!(calls[0].target, format!("{EU_BASE}/v1/transcripts"));
    assert_eq!(deps.credentials.calls()[0].region.as_deref(), Some("eu"));
}

#[tokio::test]
async fn assembly_route_sends_no_authorization_without_a_key() {
    let mut deps = TestDeps::default();
    deps.key = None;
    let app = deps.app();
    let (status, _) = call(
        &app,
        request("GET", "/assemblyai/v1/transcripts", None, b"", None),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(
        header_text(&deps.routes.calls()[0].headers, "authorization"),
        None
    );
}

#[tokio::test]
async fn assembly_route_treats_a_non_object_body_as_not_streaming() {
    let deps = TestDeps::default();
    let app = deps.app();
    let (status, _) = call(
        &app,
        request(
            "POST",
            "/assemblyai/v2/transcript",
            Some("application/json"),
            b"[]",
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(deps.routes.calls()[0].is_streaming_request, Some(false));
}

#[tokio::test]
async fn assembly_route_answers_400_for_an_invalid_json_body() {
    let deps = TestDeps::default();
    let app = deps.app();
    let (status, body) = call(
        &app,
        request(
            "POST",
            "/assemblyai/v2/transcript",
            Some("application/json"),
            br#"{"stream": "#,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error_message(&body), "the request body is not valid JSON");
    assert!(deps.routes.calls().is_empty());
}

#[tokio::test]
async fn assembly_route_reads_the_stream_flag_without_the_cached_body() {
    let deps = TestDeps::default();
    let app = deps.app();
    let (status, _) = call(
        &app,
        request_without_cached_body(
            "POST",
            "/assemblyai/v2/transcript",
            Some("application/json"),
            br#"{"stream": true}"#,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(deps.routes.calls()[0].is_streaming_request, Some(true));
}

#[tokio::test]
async fn assembly_route_treats_a_form_body_without_the_cached_body_as_not_streaming() {
    let deps = TestDeps::default();
    let app = deps.app();
    let (status, _) = call(
        &app,
        request_without_cached_body(
            "POST",
            "/assemblyai/v2/transcript",
            Some("application/x-www-form-urlencoded"),
            b"stream=true",
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(deps.routes.calls()[0].is_streaming_request, Some(false));
}

#[tokio::test]
async fn assembly_route_does_not_stream_a_form_body() {
    let deps = TestDeps::default();
    let app = deps.app();
    let (status, _) = call(
        &app,
        request(
            "POST",
            "/assemblyai/v2/transcript",
            Some("application/x-www-form-urlencoded"),
            b"stream=true",
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(deps.routes.calls()[0].is_streaming_request, Some(false));
}

#[rstest]
#[case::true_value(r#"{"stream": true}"#, true)]
#[case::false_value(r#"{"stream": false}"#, false)]
#[case::text_value(r#"{"stream": "true"}"#, false)]
#[case::number_value(r#"{"stream": 1}"#, false)]
#[case::no_field(r#"{"audio_url": "https://example.com/a.mp3"}"#, false)]
#[tokio::test]
async fn assembly_route_streams_only_a_literal_true(#[case] body: &str, #[case] streaming: bool) {
    let deps = TestDeps::default();
    let app = deps.app();
    let (status, _) = call(
        &app,
        request(
            "POST",
            "/assemblyai/v2/transcript",
            Some("application/json"),
            body.as_bytes(),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(deps.routes.calls()[0].is_streaming_request, Some(streaming));
}

#[tokio::test]
async fn assembly_route_does_not_read_the_body_for_other_methods() {
    let deps = TestDeps::default();
    let app = deps.app();
    let (status, _) = call(
        &app,
        request(
            "PUT",
            "/assemblyai/v2/transcript",
            Some("application/json"),
            br#"{"stream": "#,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(deps.routes.calls()[0].is_streaming_request, Some(false));
}

#[rstest]
#[case::get("GET")]
#[case::post("POST")]
#[case::put("PUT")]
#[case::delete("DELETE")]
#[case::patch("PATCH")]
#[tokio::test]
async fn assembly_route_accepts_every_listed_method(#[case] method: &str) {
    let deps = TestDeps::default();
    let app = deps.app();
    let (status, _) = call(
        &app,
        request(method, "/assemblyai/v1/transcripts", None, b"", None),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(deps.routes.calls()[0].method, method);
}
