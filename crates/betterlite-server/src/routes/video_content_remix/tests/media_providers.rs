#![cfg(test)]

use super::super::openai::AuthorizationError;
use super::{
    Body, Creator, Creators, Duration, Failure, HeaderMap, Headers, HttpReply, Json, JsonValue,
    Params, Request, StatusCode, UpstreamResponse, VideoConfigTag, VideoEnvironment, VideoLogging,
    VideoRequestContext, configured, eden_media_router, hosted, reply, serve, to_bytes,
};
use betterlite_core::api::video_generation_call::providers::VideoGenerationProviders as _;
use betterlite_core::api::videos_http_transport::video_config::VideoHttpConfig as _;
use betterlite_openai::stream::SseParser;
use rstest::rstest;
use tower::ServiceExt as _;

#[tokio::test]
async fn missing_credentials() {
    let Creator::Hosted(host) = hosted(&configured("cinema")) else {
        panic!("expected hosted")
    };
    let params = Params::new();
    let creators = Creators::for_call(host, 0, &params);
    assert!(matches!(
        creators.fal.get_complete_url("demo", None, &params),
        Err(Failure::Queue(AuthorizationError::Fal(_)))
    ));
    assert!(matches!(
        creators.runway.get_complete_url("demo", None, &params),
        Err(Failure::Queue(AuthorizationError::Runway(_)))
    ));
}

#[rstest]
#[case::fal(
    VideoConfigTag::FalAi,
    "Key private",
    ("https://queue.fal.run", "fal-ai/demo", "/fal-ai/demo/requests/abc"),
    "prompt",
    br#"{"request_id":"abc"}"#
)]
#[case::runway(
    VideoConfigTag::RunwayMl,
    "Bearer private",
    ("https://api.dev.runwayml.com/v1", "text_to_video", "/tasks/abc"),
    "promptText",
    br#"{"id":"abc","status":"PENDING"}"#
)]
#[tokio::test]
async fn queued_job(
    #[case] tag: VideoConfigTag,
    #[case] key: &str,
    #[case] urls: (&str, &str, &str),
    #[case] field: &str,
    #[case] body: &[u8],
) {
    let (base, endpoint, content) = urls;
    let Creator::Hosted(host) = hosted(&configured("cinema")) else {
        panic!("expected hosted")
    };
    let params = Params::from([("api_key".to_owned(), Json::Text("private".to_owned()))]);
    let creators = Creators::for_call(host, 123, &params);
    let (provider, _source) = creators.video_config(&tag).unwrap();
    assert!(!provider.use_multipart_form_data());
    let model = "fal-ai/demo";
    let url = provider.get_complete_url(model, None, &params).unwrap();
    assert_eq!(url, base);
    let headers = provider.validate_environment(VideoEnvironment {
        headers: &Headers::new(),
        model,
        api_key: None,
        litellm_params: Some(&params),
    });
    assert_eq!(headers.get("Authorization").unwrap(), key);
    let context = VideoRequestContext {
        api_base: &url,
        litellm_params: &params,
        headers: &headers,
    };
    let (data, files, destination) = provider
        .transform_video_create_request(model, "river", &Params::new(), context)
        .unwrap();
    assert!(files.is_empty());
    assert_eq!(destination, format!("{base}/{endpoint}"));
    assert_eq!(data.get(field), Some(&Json::Text("river".to_owned())));
    let id = created_id(provider, model, body, &data);
    let (download, query) = provider
        .transform_video_content_request(&id, None, context)
        .unwrap();
    assert_eq!(download, format!("{base}{content}"));
    assert!(query.is_empty());
}

fn created_id(provider: &Creator, model: &str, body: &[u8], data: &Params) -> String {
    let raw = UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: body.to_vec(),
    };
    let reply = HttpReply {
        raw_response: &raw,
        logging_obj: &mut VideoLogging::default(),
        custom_llm_provider: None,
    };
    let video = provider
        .transform_video_create_response(model, reply, Some(data))
        .unwrap();
    assert_eq!(video.status, "queued");
    video.id
}

use super::{JsonValue, VideoCallArgs, args, job};
use betterlite_core::api::video_generation_call::VideoGenerationRequest;
use betterlite_core::api::video_generation_call::options::requested_optional_params;
use betterlite_core::api::video_generation_call::providers::VideoGenerationConfig as _;
use betterlite_core::operation::video_generation::Job;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{serve, serve_each};
use betterlite_openai::openai_video_identifiers::ids::encode_video_id_with_provider;
use std::time::Duration;

fn timeout_reply(content_type: &str, body: &[u8]) -> Vec<u8> {
    let mut answer = format!(
        "HTTP/1.1 504 Gateway Timeout\r\ncontent-length: {}\r\nconnection: close\r\ncontent-type: {content_type}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    answer.extend_from_slice(body);
    answer
}

fn task(provider: &str, base: &str) -> VideoCallArgs {
    let mut call = args(false);
    let id = encode_video_id_with_provider("a", provider, Some("fal-ai/demo"));
    call.fields
        .insert("api_base".to_owned(), JsonValue::from(base));
    call.fields
        .insert("api_key".to_owned(), JsonValue::from("job-secret"));
    call.fields
        .insert("video_id".to_owned(), JsonValue::from(id));
    call.fields
        .insert("custom_llm_provider".to_owned(), JsonValue::from(provider));
    call
}

#[rstest]
#[case::fal("fal_ai", "/fal-ai/demo/requests/a", "Key job-secret")]
#[case::runway("runwayml", "/tasks/a", "Bearer job-secret")]
#[tokio::test]
async fn artifact_credentials(#[case] provider: &str, #[case] path: &str, #[case] auth: &str) {
    let artifact = serve(reply("200 OK", &[], "mp4"), Duration::ZERO).unwrap();
    let url = format!("http://{}/movie", artifact.address);
    let body = format!(r#"{{"status":"SUCCEEDED","output":["{url}"],"video":{{"url":"{url}"}}}}"#);
    let queue = serve(
        reply("200 OK", &[("content-type", "application/json")], &body),
        Duration::ZERO,
    )
    .unwrap();
    let call = task(provider, &format!("http://{}", queue.address));
    let bytes = job("cinema")
        .await
        .direct
        .content(call.fields)
        .await
        .unwrap();
    assert_eq!(bytes, b"mp4");
    let sent = queue.finish().unwrap();
    assert_eq!(sent.line, format!("GET {path} HTTP/1.1"));
    assert!(sent.head.contains(auth));
    let fetch = artifact.finish().unwrap();
    assert_eq!(fetch.line, "GET /movie HTTP/1.1");
    assert!(!fetch.head.to_ascii_lowercase().contains("authorization"));
    assert!(!fetch.head.contains("job-secret"));
    assert!(!fetch.head.to_ascii_lowercase().contains("x-runway-version"));
}

#[tokio::test]
async fn fal_completed_probe() {
    let queue = serve_each(vec![
        reply("200 OK", &[], r#"{"status":"COMPLETED","request_id":"a"}"#),
        reply(
            "200 OK",
            &[],
            r#"{"video":{"url":"https://artifacts.example/movie"}}"#,
        ),
    ])
    .unwrap();
    let call = task("fal_ai", &format!("http://{}", queue.address));
    let result = job("cinema")
        .await
        .direct
        .call(Job::Status, call)
        .await
        .unwrap();
    assert_eq!(
        result.get("status").and_then(JsonValue::as_str),
        Some("completed")
    );
    let requests = queue.finish().unwrap();
    let [status, probe] = requests.as_slice() else {
        panic!("expected two requests")
    };
    assert_eq!(status.line, "GET /fal-ai/demo/requests/a/status HTTP/1.1");
    assert_eq!(probe.line, "GET /fal-ai/demo/requests/a HTTP/1.1");
    assert!(status.head.contains("Key job-secret"));
    assert!(probe.head.contains("Key job-secret"));
}

#[tokio::test]
async fn runway_create() {
    let queue = serve(
        reply("200 OK", &[], r#"{"id":"job","status":"PENDING"}"#),
        Duration::ZERO,
    )
    .unwrap();
    let mut call = task("runwayml", &format!("http://{}", queue.address));
    call.fields.remove("video_id");
    call.fields
        .insert("model".to_owned(), JsonValue::from("runwayml/gen4_turbo"));
    call.fields
        .insert("prompt".to_owned(), JsonValue::from("flight"));
    call.fields.insert(
        "input_reference".to_owned(),
        JsonValue::from("https://example.test/plane"),
    );
    let result = job("cinema")
        .await
        .direct
        .call(Job::Generation, call)
        .await
        .unwrap();
    assert_eq!(
        result.get("status").and_then(JsonValue::as_str),
        Some("queued")
    );
    let sent = queue.finish().unwrap();
    assert_eq!(sent.line, "POST /image_to_video HTTP/1.1");
    assert!(sent.head.contains("Bearer job-secret"));
    assert!(sent.head.contains("x-runway-version: 2024-11-06"));
    assert!(sent.body.contains("promptImage"));
    assert!(!sent.body.contains("job-secret"));
}

#[tokio::test]
async fn hosted_content() {
    let creator = hosted(&configured("cinema"));
    assert!(creator.use_multipart_form_data());
    let mut call = VideoGenerationRequest::new("sun".to_owned());
    call.kwargs.insert(
        "input_reference".to_owned(),
        Json::Text("https://example.test".to_owned()),
    );
    let options = requested_optional_params(&mut call).unwrap();
    let mapped = creator.map_openai_params(&options.video, "omni", false);
    assert!(!mapped.contains_key("input_reference"));
    let raw = UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: b"video".to_vec(),
    };
    assert_eq!(
        creator
            .transform_video_content_response(&raw, &mut VideoLogging::default())
            .unwrap(),
        b"video"
    );
}
use super::VideoRouterError;
use betterlite_core::api::video_router_calls::types::VideoUpload;
use betterlite_error::error::ErrorClass;

#[rstest]
#[case::fal("fal_ai", "fal_ai/fal-ai/demo")]
#[case::runway("runwayml", "runwayml/gen4_turbo")]
#[tokio::test]
async fn queued_upload(#[case] provider: &str, #[case] model: &str) {
    let mut call = task(provider, "http://127.0.0.1:9");
    call.fields.remove("video_id");
    call.fields
        .insert("model".to_owned(), JsonValue::from(model));
    call.fields
        .insert("prompt".to_owned(), JsonValue::from("a bird"));
    call.uploads.push(VideoUpload {
        field: "input_reference".to_owned(),
        filename: "bird.png".to_owned(),
        content_type: Some("image/png".to_owned()),
        bytes: b"image".to_vec(),
    });
    let Err(VideoRouterError::Mapped { class, message }) =
        job("cinema").await.direct.call(Job::Generation, call).await
    else {
        panic!("expected invalid reference")
    };
    assert_eq!(class.metadata().status_code, 400);
    assert!(matches!(class, ErrorClass::BadRequest(_)));
    assert!(message.contains("input_reference"));
}

#[rstest]
#[case::fal("fal_ai", "failed")]
#[case::runway("runwayml", "queued")]
#[tokio::test]
async fn status_error_body(#[case] provider: &str, #[case] expected: &str) {
    let queue = serve_each(vec![
        reply("404 Not Found", &[], r#"{"detail":"missing"}"#),
        reply("502 Bad Gateway", &[], "not JSON"),
    ])
    .unwrap();
    let base = format!("http://{}", queue.address);
    let video = job("cinema")
        .await
        .direct
        .call(Job::Status, task(provider, &base))
        .await
        .unwrap();
    assert_eq!(video.get("status").unwrap(), expected);
    if provider == "fal_ai" {
        assert_eq!(video.pointer("/error/code").unwrap(), "fal_error");
    } else {
        assert_eq!(video.get("id").unwrap(), "");
    }
    let Err(VideoRouterError::Mapped { class, .. }) = job("cinema")
        .await
        .direct
        .call(Job::Status, task(provider, &base))
        .await
    else {
        panic!("expected status decoding failure")
    };
    assert_eq!(class.metadata().status_code, 500);
    assert_eq!(queue.finish().unwrap().len(), 2);
}

#[rstest]
#[case::fal_result("fal_ai", false, "404 Not Found", 404)]
#[case::fal_artifact("fal_ai", true, "403 Forbidden", 403)]
#[case::runway_artifact("runwayml", true, "404 Not Found", 404)]
#[case::runway_denied("runwayml", true, "403 Forbidden", 403)]
#[tokio::test]
async fn content_failure(
    #[case] provider: &str,
    #[case] artifact: bool,
    #[case] status: &str,
    #[case] code: u16,
) {
    let failed = reply(
        status,
        &[("x-request-id", "failed-get")],
        r#"{"detail":"missing"}"#,
    );
    let origin = serve(failed, Duration::ZERO).unwrap();
    let url = format!("http://{}/movie", origin.address);
    let queue = artifact.then(|| {
        let body = format!(r#"{{"output":["{url}"],"video":{{"url":"{url}"}}}}"#);
        serve(reply("200 OK", &[], &body), Duration::ZERO).unwrap()
    });
    let address = queue
        .as_ref()
        .map_or(origin.address, |server| server.address);
    let call = task(provider, &format!("http://{address}"));
    let Err(VideoRouterError::MappedWithHeaders { class, headers, .. }) =
        job("cinema").await.direct.content(call.fields).await
    else {
        panic!("expected a mapped content error")
    };
    assert_eq!(headers["x-request-id"], "failed-get");
    assert_eq!(class.metadata().status_code, code);
    if code == 404 {
        assert!(matches!(class, ErrorClass::NotFound(_)));
    } else if provider == "fal_ai" {
        assert!(matches!(class, ErrorClass::PermissionDenied(_)));
    } else {
        assert!(matches!(class, ErrorClass::Api(_)));
    }
    if let Some(server) = queue {
        assert!(server.finish().unwrap().line.starts_with("GET "));
    }
    assert!(origin.finish().unwrap().line.starts_with("GET "));
}
use super::{
    BTreeMap, Body, ConfigLoader, Method, ProxyRouter, Request, RouterConstruction, RouterParts,
    state_for,
};
use crate::routes::tests::router;
use axum::Router;
use axum::http::{HeaderValue, StatusCode};
use betterlite_core::api::fal::video_results::error::VideoResultsError;
use std::net::SocketAddr;
use tower::ServiceExt as _;

fn missing_result() -> UpstreamResponse {
    let mut headers = HeaderMap::new();
    headers.insert("x-request-id", HeaderValue::from_static("original"));
    UpstreamResponse {
        status: 404,
        headers,
        body: br#"{"detail":"missing"}"#.to_vec(),
    }
}

#[rstest]
#[case::fal_result(VideoConfigTag::FalAi, false, 404)]
#[case::fal_artifact(VideoConfigTag::FalAi, true, 403)]
#[case::runway_artifact(VideoConfigTag::RunwayMl, true, 403)]
#[tokio::test]
async fn content_error_headers(
    #[case] tag: VideoConfigTag,
    #[case] artifact: bool,
    #[case] expected_status: u16,
) {
    let Creator::Hosted(host) = hosted(&configured("cinema")) else {
        panic!("expected hosted")
    };
    let creators = Creators::for_call(host, 0, &Params::new());
    let (provider, _source) = creators.video_config(&tag).unwrap();
    let origin = artifact.then(|| {
        let denied = reply("403 Forbidden", &[("x-request-id", "original")], "denied");
        serve(denied, Duration::ZERO).unwrap()
    });
    let raw = origin.as_ref().map_or_else(missing_result, |server| {
        let url = format!("http://{}/movie", server.address);
        UpstreamResponse {
            status: 200,
            headers: HeaderMap::new(),
            body: format!(r#"{{"video":{{"url":"{url}"}},"output":["{url}"]}}"#).into_bytes(),
        }
    });
    let failure = provider
        .async_transform_video_content_response(&raw, &mut VideoLogging::default())
        .await
        .unwrap_err();
    let facts = provider.error_facts(&failure);
    assert_eq!(facts.status_code, Some(expected_status));
    assert_eq!(facts.headers.get("x-request-id").unwrap(), "original");
    if let Some(server) = origin {
        assert_eq!(server.finish().unwrap().line, "GET /movie HTTP/1.1");
    }
}

fn timeout_app(address: SocketAddr) -> Router {
    let yaml = format!(
        "general_settings:\n  master_key: sk-master\nmodel_list:\n  - model_name: fal-ai/demo\n    litellm_params: {{model: fal_ai/fal-ai/demo, api_key: provider, api_base: 'http://{address}', timeout: 120}}\n    model_info: {{id: media-0}}\n"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&yaml)
    .unwrap();
    let state = state_for(&config);
    let parts = RouterParts::from_config(&config, false, RouterConstruction::default());
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
    router(state, Router::new(), Router::new())
}

async fn artifact_status(answer: Vec<u8>) -> StatusCode {
    let artifact = serve_each(vec![answer]).unwrap();
    let url = format!("http://{}/movie", artifact.address);
    let body = format!(r#"{{"video":{{"url":"{url}"}}}}"#);
    let queue = serve_each(vec![reply("200 OK", &[], &body)]).unwrap();
    let app = timeout_app(queue.address);
    let id = encode_video_id_with_provider("video_1", "fal_ai", Some("fal-ai/demo"));
    let uri = format!("/videos/{id}/content");
    let request = Request::builder()
        .method(Method::GET)
        .uri(uri.as_str())
        .header("authorization", "Bearer sk-master")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(artifact.finish().unwrap().len(), 1);
    assert_eq!(queue.finish().unwrap().len(), 1);
    response.status()
}

const TIMEOUT_LE: &[u8] = b"R\0e\0q\0u\0e\0s\0t\0 \0t\0i\0m\0e\0d\0 \0o\0u\0t\0";
const TIMEOUT_BE: &[u8] = b"\0R\0e\0q\0u\0e\0s\0t\0 \0t\0i\0m\0e\0d\0 \0o\0u\0t";

#[rstest]
#[case::plain(reply("504 Gateway Timeout", &[], "Request timed out"), StatusCode::REQUEST_TIMEOUT)]
#[case::utf16le(
    timeout_reply("text/plain; charset=utf-16le", TIMEOUT_LE),
    StatusCode::REQUEST_TIMEOUT
)]
#[case::utf16_le(
    timeout_reply("text/plain; charset=utf-16-le", TIMEOUT_LE),
    StatusCode::REQUEST_TIMEOUT
)]
#[case::utf16_be(
    timeout_reply("text/plain; charset=utf-16-be", TIMEOUT_BE),
    StatusCode::REQUEST_TIMEOUT
)]
#[case::underscore_le(
    timeout_reply("text/plain; charset=utf_16le", TIMEOUT_LE),
    StatusCode::REQUEST_TIMEOUT
)]
#[case::underscore_be(
    timeout_reply("text/plain; charset=utf_16be", TIMEOUT_BE),
    StatusCode::REQUEST_TIMEOUT
)]
#[case::non_ascii_name(
    timeout_reply("text/plain; charset=utf-16-le; name=\"\u{e9}.txt\"", TIMEOUT_LE),
    StatusCode::REQUEST_TIMEOUT
)]
#[case::dotted_le(
    timeout_reply("text/plain; charset=utf.16le", TIMEOUT_LE),
    StatusCode::REQUEST_TIMEOUT
)]
#[case::dotted_be(
    timeout_reply("text/plain; charset=utf.16be", TIMEOUT_BE),
    StatusCode::REQUEST_TIMEOUT
)]
#[case::quoted_le(
    timeout_reply("text/plain; charset=\"utf-16le\"", TIMEOUT_LE),
    StatusCode::REQUEST_TIMEOUT
)]
#[case::quoted_be(
    timeout_reply("text/plain; charset=\"utf-16-be\"", TIMEOUT_BE),
    StatusCode::REQUEST_TIMEOUT
)]
#[case::quoted_dotted_le(
    timeout_reply("text/plain; charset=\"utf.16le\"", TIMEOUT_LE),
    StatusCode::REQUEST_TIMEOUT
)]
#[case::quoted_dotted_be(
    timeout_reply("text/plain; charset=\"utf.16be\"", TIMEOUT_BE),
    StatusCode::REQUEST_TIMEOUT
)]
#[case::trailing_space(
    timeout_reply("text/plain; charset=\"utf-16-le\"\u{a0}", TIMEOUT_LE),
    StatusCode::REQUEST_TIMEOUT
)]
#[case::quoted_space(
    timeout_reply("text/plain; charset=\"utf-16-le\u{a0}\"", b"Request timed out"),
    StatusCode::REQUEST_TIMEOUT
)]
#[case::little_unmarked(
    timeout_reply("text/plain; charset=unicodelittleunmarked", TIMEOUT_LE),
    StatusCode::REQUEST_TIMEOUT
)]
#[case::unicode(
    timeout_reply("text/plain; charset=unicode", b"Request timed out"),
    StatusCode::REQUEST_TIMEOUT
)]
#[case::non_ascii_dash(
    timeout_reply("text/plain; charset=\"utf\u{2011}16le\"", b"Request timed out"),
    StatusCode::REQUEST_TIMEOUT
)]
#[case::upstream_failure(reply("504 Gateway Timeout", &[], "upstream failure"), StatusCode::GATEWAY_TIMEOUT)]
#[case::bom_le(
    timeout_reply(
        "text/plain; charset=u16",
        b"\xff\xfeR\0e\0q\0u\0e\0s\0t\0 \0t\0i\0m\0e\0d\0 \0o\0u\0t\0"
    ),
    StatusCode::REQUEST_TIMEOUT
)]
#[case::bom_be(
    timeout_reply(
        "text/plain; charset=u16",
        b"\xfe\xff\0R\0e\0q\0u\0e\0s\0t\0 \0t\0i\0m\0e\0d\0 \0o\0u\0t"
    ),
    StatusCode::REQUEST_TIMEOUT
)]
#[case::missing_bom(
    timeout_reply("text/plain; charset=u16", TIMEOUT_LE),
    StatusCode::INTERNAL_SERVER_ERROR
)]
#[case::extended(
    timeout_reply("text/plain; charset*=UTF-8''utf-16le", TIMEOUT_LE),
    StatusCode::REQUEST_TIMEOUT
)]
#[case::percent_encoded(
    timeout_reply("text/plain; charset*=UTF-8''utf%2D16le", TIMEOUT_LE),
    StatusCode::REQUEST_TIMEOUT
)]
#[case::continuation(
    timeout_reply("text/plain; charset*1=le; charset*0*=UTF-8''utf-16", TIMEOUT_LE),
    StatusCode::REQUEST_TIMEOUT
)]
#[case::utf7(
    timeout_reply(
        "text/plain; charset=utf-7",
        b"+AFI-\x65\x71\x75\x65\x73\x74 timed out"
    ),
    StatusCode::REQUEST_TIMEOUT
)]
#[case::ibm500(
    timeout_reply(
        "text/plain; charset=ibm500",
        b"\xd9\x85\x98\xa4\x85\xa2\xa3@\xa3\x89\x94\x85\x84@\x96\xa4\xa3"
    ),
    StatusCode::REQUEST_TIMEOUT
)]
#[case::split_charset(
    timeout_reply("text/plain; charset*0=utf-16; charset*1=le", TIMEOUT_LE),
    StatusCode::REQUEST_TIMEOUT
)]
#[case::invalid_index(
    timeout_reply("text/plain; charset*+1=utf-16le", TIMEOUT_LE),
    StatusCode::GATEWAY_TIMEOUT
)]
#[tokio::test]
async fn artifact_timeout_status(#[case] answer: Vec<u8>, #[case] expected: StatusCode) {
    assert_eq!(artifact_status(answer).await, expected);
}

#[rstest]
#[case::ibm500_parameter(
    "text/plain; charset*=IBM500''%a4%a3%86%60%f1%f6%93%85",
    TIMEOUT_LE,
    StatusCode::REQUEST_TIMEOUT
)]
#[case::hz(
    "text/plain; charset=hz-gb-2312",
    b"Request ~\ntimed out",
    StatusCode::REQUEST_TIMEOUT
)]
#[case::unicode_escape(
    "text/plain; charset=unicode_escape",
    b"Request\\x20timed\\x20out",
    StatusCode::REQUEST_TIMEOUT
)]
#[case::raw_unicode_escape(
    "text/plain; charset=raw_unicode_escape",
    b"Request\\u0020timed\\u0020out",
    StatusCode::REQUEST_TIMEOUT
)]
#[case::punycode(
    "text/plain; charset=punycode",
    b"Request timed out-",
    StatusCode::REQUEST_TIMEOUT
)]
#[case::iso2022_jp(
    "text/plain; charset=iso2022_jp",
    b"Request\x1b(B timed out",
    StatusCode::REQUEST_TIMEOUT
)]
#[case::iso2022_jp_1(
    "text/plain; charset=iso2022_jp_1",
    b"Request\x1b(J timed out",
    StatusCode::REQUEST_TIMEOUT
)]
#[case::iso2022_jp_2(
    "text/plain; charset=iso2022_jp_2",
    b"Request\x1b$(D\x1b(B timed out",
    StatusCode::REQUEST_TIMEOUT
)]
#[case::iso2022_jp_3(
    "text/plain; charset=iso2022_jp_3",
    b"Request\x1b$(O\x1b(B timed out",
    StatusCode::REQUEST_TIMEOUT
)]
#[case::iso2022_jp_2004(
    "text/plain; charset=iso2022_jp_2004",
    b"Request\x1b$(Q\x1b(B timed out",
    StatusCode::REQUEST_TIMEOUT
)]
#[case::iso2022_jp_ext(
    "text/plain; charset=iso2022_jp_ext",
    b"Request\x1b(I\x1b(B timed out",
    StatusCode::REQUEST_TIMEOUT
)]
#[case::iso2022_kr(
    "text/plain; charset=iso2022_kr",
    b"Request\x1b$)C timed out",
    StatusCode::REQUEST_TIMEOUT
)]
#[case::johab(
    "text/plain; charset=johab",
    b"Request timed out",
    StatusCode::REQUEST_TIMEOUT
)]
#[case::utf32_parameter(
    "text/plain; charset*=utf-32''h%00%00%00z%00%00%00",
    b"Request ~\ntimed out",
    StatusCode::REQUEST_TIMEOUT
)]
#[case::utf32_malformed_label(
    "text/plain; charset*=utf-32''utf7",
    b"+AFI-\x65\x71\x75\x65\x73\x74 timed out",
    StatusCode::REQUEST_TIMEOUT
)]
#[case::punycode_malformed_label(
    "text/plain; charset*=punycode''hz-0",
    b"Request ~\ntimed out",
    StatusCode::GATEWAY_TIMEOUT
)]
#[case::named_space(
    "text/plain; charset=unicode_escape",
    b"Request\\N{space}timed out",
    StatusCode::REQUEST_TIMEOUT
)]
#[case::named_comma(
    "text/plain; charset=unicode_escape",
    b"Request\\N{COMMA}timed out",
    StatusCode::GATEWAY_TIMEOUT
)]
#[case::punycode_newline(
    "text/plain; charset=punycode",
    b"Request timed out-\n",
    StatusCode::REQUEST_TIMEOUT
)]
#[case::punycode_suffix(
    "text/plain; charset=punycode",
    b"Request timed out-dtb",
    StatusCode::GATEWAY_TIMEOUT
)]
#[case::punycode_non_utf8_suffix(
    "text/plain; charset=punycode",
    b"Request timed out-\xff",
    StatusCode::REQUEST_TIMEOUT
)]
#[case::punycode_after_invalid(
    "text/plain; charset=punycode",
    b"Request timed out-!dtb",
    StatusCode::REQUEST_TIMEOUT
)]
#[case::hz_unassigned_parameter(
    "text/plain; charset*=hz''utf7%7E%7B%2A%21%7E%7D",
    b"+AFI-\x65quest timed out",
    StatusCode::REQUEST_TIMEOUT
)]
#[case::hz_unassigned_replacement(
    "text/plain; charset=hz",
    b"~{*~}Request timed out",
    StatusCode::REQUEST_TIMEOUT
)]
#[case::iso2022_jp_parameter_shifts(
    "text/plain; charset*=iso-2022-jp''h%1B%28J%1B%28Bz",
    b"Request ~\ntimed out",
    StatusCode::REQUEST_TIMEOUT
)]
#[case::iso2022_jp_parameter_g1_shift(
    "text/plain; charset*=iso-2022-jp''h%1B%24B%1B%29Jz",
    b"Request ~\ntimed out",
    StatusCode::GATEWAY_TIMEOUT
)]
#[case::iso2022_jp_parameter_g1_pairs(
    "text/plain; charset*=iso-2022-jp''h%1B%24%29Bz",
    b"Request ~\ntimed out",
    StatusCode::REQUEST_TIMEOUT
)]
#[case::iso2022_jp_parameter_katakana(
    "text/plain; charset*=iso-2022-jp''h%1B%28I%1B%28Bz",
    b"Request ~\ntimed out",
    StatusCode::GATEWAY_TIMEOUT
)]
#[case::iso2022_jp_body_shifts(
    "text/plain; charset=iso2022_jp",
    b"Request\x1b(J\x1b(B timed out",
    StatusCode::REQUEST_TIMEOUT
)]
#[case::iso2022_jp_body_g1_shift(
    "text/plain; charset=iso2022_jp",
    b"Request t\x1b$B\x1b)Jim\x1b(Bed out",
    StatusCode::GATEWAY_TIMEOUT
)]
#[case::iso2022_jp_body_g1_pairs(
    "text/plain; charset=iso2022_jp",
    b"Request t\x1b$)Bim\x1b(Bed out",
    StatusCode::REQUEST_TIMEOUT
)]
#[case::iso2022_jp_literal_escape(
    "text/plain; charset=iso2022_jp",
    b"\x1b$B\x1bX\x1b(BRequest timed out",
    StatusCode::REQUEST_TIMEOUT
)]
#[case::iso2022_jp_body_katakana(
    "text/plain; charset=iso2022_jp",
    b"Request\x1b(I\x1b(B timed out",
    StatusCode::GATEWAY_TIMEOUT
)]
#[case::iso2022_jp_body_jis_pairs(
    "text/plain; charset=iso2022_jp",
    b"Request t\x1b$Bim\x1b(Bed out",
    StatusCode::GATEWAY_TIMEOUT
)]
#[case::iso2022_jp_revision(
    "text/plain; charset=iso2022_jp",
    b"Request\x1b&@\x1b$B\x1b(B timed out",
    StatusCode::REQUEST_TIMEOUT
)]
#[case::iso2022_jp_revision_rejected(
    "text/plain; charset=iso2022_jp",
    b"\x1b&@Request timed out",
    StatusCode::REQUEST_TIMEOUT
)]
#[case::iso2022_jp_revision_nested(
    "text/plain; charset=iso2022_jp",
    b"\x1b&@\x1b0Request timed out",
    StatusCode::GATEWAY_TIMEOUT
)]
#[case::iso2022_jp_revision_pairs(
    "text/plain; charset=iso2022_jp",
    b"Request t\x1b&@\x1b$Bim\x1b(Bed out",
    StatusCode::GATEWAY_TIMEOUT
)]
#[case::iso2022_jp_parameter_jis_pairs(
    "text/plain; charset*=iso-2022-jp''%1B%24Bhz%1B%28B",
    b"Request ~\ntimed out",
    StatusCode::GATEWAY_TIMEOUT
)]
#[case::jp_shift(
    "text/plain; charset=iso2022_jp_2",
    b"Request \x0e\x0ftimed out",
    StatusCode::GATEWAY_TIMEOUT
)]
#[case::kr_shift(
    "text/plain; charset=iso2022_kr",
    b"Request \x0e\x0ftimed out",
    StatusCode::REQUEST_TIMEOUT
)]
#[tokio::test]
async fn artifact_timeout_codecs(
    #[case] content_type: &str,
    #[case] body: &[u8],
    #[case] expected: StatusCode,
) {
    let answer = timeout_reply(content_type, body);
    assert_eq!(artifact_status(answer).await, expected);
}

#[tokio::test]
async fn artifact_punycode_long_valid_body_keeps_gateway_timeout() {
    let mut body = b"Request timed out".to_vec();
    let current = body.len();
    body.resize(current.saturating_add(35_000_usize), b'x');
    body.extend_from_slice(b"-k0411187a");
    let answer = timeout_reply("text/plain; charset=punycode", &body);
    assert_eq!(artifact_status(answer).await, StatusCode::GATEWAY_TIMEOUT);
}

#[tokio::test]
async fn artifact_punycode_overflow_bias_returns_request_timeout() {
    let mut body = b"Request timed out-".to_vec();
    let start = body.len();
    body.resize(start.saturating_add(39_usize), b'9');
    body.push(b'a');
    let suffix_start = body.len();
    body.resize(suffix_start.saturating_add(23_usize), b'b');
    let answer = timeout_reply("text/plain; charset=punycode", &body);
    assert_eq!(artifact_status(answer).await, StatusCode::REQUEST_TIMEOUT);
}

#[tokio::test]
async fn artifact_punycode_exact_adapt_bias_boundary_returns_request_timeout() {
    let mut body = b"Request timed out-e4423076657622168310258038970955296311a".to_vec();
    let suffix_start = body.len();
    body.resize(suffix_start.saturating_add(23_usize), b'b');
    body.push(b'z');
    let answer = timeout_reply("text/plain; charset=punycode", &body);
    assert_eq!(artifact_status(answer).await, StatusCode::REQUEST_TIMEOUT);
}

#[tokio::test]
async fn missing_content_url() {
    let Creator::Hosted(host) = hosted(&configured("cinema")) else {
        panic!("expected hosted")
    };
    let creators = Creators::for_call(host, 0, &Params::new());
    let raw = UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: b"{}".to_vec(),
    };
    let failure = creators
        .fal
        .async_transform_video_content_response(&raw, &mut VideoLogging::default())
        .await
        .unwrap_err();
    assert!(matches!(
        failure,
        Failure::Result(VideoResultsError::MissingVideoUrl)
    ));
    let missing = creators.fal.error_facts(&failure);
    assert_eq!(missing.status_code, None);
    assert!(missing.headers.is_empty());
}

#[rstest]
#[case::chat("/v1/chat/completions", r#"{"model":"media","messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":true}}"#, "/choices/0/delta/content", Some("0.125"))]
#[case::text(
    "/v1/completions",
    r#"{"model":"media","prompt":"hi","stream":true}"#,
    "/choices/0/text",
    None
)]
#[tokio::test]
async fn eden_chat_stream_cost(
    #[case] path: &str,
    #[case] sent: &str,
    #[case] text: &str,
    #[case] cost: Option<&str>,
) {
    let response = reply(
        "200 OK",
        &[("content-type", "text/event-stream")],
        concat!(
            "data: {\"id\":\"usage-eden\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"openai/gpt-4o-mini\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hello\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1,\"total_tokens\":2},\"cost\":0.125,\"x-edenai-cost\":\"0.25\"}\n\n",
            "data: [DONE]\n\n"
        ),
    );
    let upstream = serve(response, Duration::ZERO).unwrap();
    let app = eden_media_router(
        "openai/gpt-4o-mini",
        &format!("http://{}/v3", upstream.address),
    );
    let request = Request::post(path)
        .header("authorization", "Bearer sk-test")
        .header("content-type", "application/json")
        .body(Body::from(sent.to_owned()))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 16_384).await.unwrap();
    let frames: Vec<JsonValue> = SseParser::default()
        .push(&body)
        .unwrap()
        .into_iter()
        .filter_map(|frame| serde_json::from_slice(&frame).ok())
        .collect();
    assert!(
        frames
            .iter()
            .any(|frame| frame.pointer(text).and_then(JsonValue::as_str) == Some("hello"))
    );
    let usage = frames
        .iter()
        .find_map(|frame| frame.pointer("/usage/cost").cloned());
    if let Some(expected) = cost {
        assert_eq!(usage, Some(serde_json::from_str(expected).unwrap()));
    }
    tokio::task::spawn_blocking(move || upstream.finish())
        .await
        .unwrap()
        .unwrap();
}
