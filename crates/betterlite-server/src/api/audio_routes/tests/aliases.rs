use axum::Router;
use axum::body::Body;
use axum::http::StatusCode;
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use tower::ServiceExt as _;

use super::support::{
    AUTH_CONFIG, BOTH_CONFIG, FakeCalls, Part, SPEECH_BODY, WHISPER_CONFIG, audio_state,
    authenticated_request, body_bytes, body_json, config_with, full_router, multipart, post,
    post_json, transcription_form,
};

pub(super) async fn run() {
    aliases().await;
    no_provider_aliases().await;
    missing_transcription_file().await;
    unauthorized_aliases().await;
}

async fn aliases() {
    for uri in ["/audio/speech", "/v1/audio/speech"] {
        let calls = FakeCalls::new();
        calls.speech_bytes(&[&[0_u8, 1, 2]], Some("audio/wav"));
        let config = config_with(AUTH_CONFIG, &[]);
        let response = post(
            audio_state(&config, None, &calls, None),
            uri,
            &[
                ("content-type", "application/json"),
                ("authorization", "Bearer sk-test"),
            ],
            None,
            Body::from(SPEECH_BODY),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_bytes(response).await, vec![0_u8, 1, 2]);
        assert_eq!(calls.speech_count(), 1);
    }
    for uri in ["/audio/transcriptions", "/v1/audio/transcriptions"] {
        transcription_alias(uri).await;
    }
}

async fn transcription_alias(uri: &str) {
    let calls = FakeCalls::new();
    let config = config_with(AUTH_CONFIG, &[]);
    let form = transcription_form("whisper");
    let response = post(
        audio_state(&config, None, &calls, None),
        uri,
        &[
            ("content-type", form.0.as_str()),
            ("authorization", "Bearer sk-test"),
        ],
        None,
        Body::from(form.1),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body.get("text").and_then(JsonValue::as_str), Some("Hello"));
    assert_eq!(calls.transcription_count(), 1);
}

async fn no_provider_aliases() {
    let calls = FakeCalls::new();
    let config = config_with(BOTH_CONFIG, &[]);
    let state = audio_state(&config, None, &calls, None);
    for uri in [
        "/openai/v1/audio/speech",
        "/openai/v1/audio/transcriptions",
        "/deployments/tts/audio/speech",
    ] {
        let response = post_json(state.clone(), uri, SPEECH_BODY).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    assert_eq!(calls.speech_count(), 0);
    assert_eq!(calls.transcription_count(), 0);
}

async fn missing_transcription_file() {
    let calls = FakeCalls::new();
    let config = config_with(WHISPER_CONFIG, &[]);
    let form = multipart(&[
        Part {
            name: "file",
            filename: None,
            content_type: None,
            value: b"not-a-file",
        },
        Part {
            name: "model",
            filename: None,
            content_type: None,
            value: b"whisper",
        },
    ]);
    let response = post(
        audio_state(&config, None, &calls, None),
        "/v1/audio/transcriptions",
        &[("content-type", form.0.as_str())],
        None,
        Body::from(form.1),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = body_json(response).await;
    assert_missing_file_detail(&body);
    assert_eq!(calls.transcription_count(), 0);
}

fn assert_missing_file_detail(body: &JsonValue) {
    let detail = body
        .get("detail")
        .and_then(JsonValue::as_array)
        .expect("the validation entries");
    assert_eq!(detail.len(), 1);
    assert_eq!(
        detail[0].get("type").and_then(JsonValue::as_str),
        Some("missing")
    );
    assert_eq!(
        detail[0].get("msg").and_then(JsonValue::as_str),
        Some("Field required")
    );
    assert_eq!(
        detail[0].get("loc").cloned(),
        Some(JsonValue::from(vec![
            JsonValue::from("body"),
            JsonValue::from("file")
        ]))
    );
    assert_eq!(detail[0].get("input").cloned(), Some(JsonValue::Null));
}

struct RejectedCredential {
    bearer: Option<&'static str>,
    status: StatusCode,
    message: &'static str,
    error_type: &'static str,
    param: Option<&'static str>,
    code: &'static str,
}

const REJECTED_CREDENTIALS: [RejectedCredential; 2] = [
    RejectedCredential {
        bearer: None,
        status: StatusCode::UNAUTHORIZED,
        message: "Authentication Error, No api key passed in.",
        error_type: "auth_error",
        param: Some("None"),
        code: "401",
    },
    RejectedCredential {
        bearer: Some("Bearer wrong-key"),
        status: StatusCode::BAD_REQUEST,
        message: "No connected db.",
        error_type: "no_db_connection",
        param: None,
        code: "400",
    },
];

// the shared auth middleware answers as LiteLLM does: no key is 401, a wrong key with no db is 400
async fn unauthorized_aliases() {
    let application = full_router(&config_with(AUTH_CONFIG, &[]));
    assert_alias_rejections(&application, "/audio/speech").await;
    assert_alias_rejections(&application, "/v1/audio/speech").await;
    assert_alias_rejections(&application, "/audio/transcriptions").await;
    assert_alias_rejections(&application, "/v1/audio/transcriptions").await;
}

async fn alias_answer(application: &Router, uri: &str, bearer: Option<&str>) -> Response {
    application
        .clone()
        .oneshot(authenticated_request(uri, bearer))
        .await
        .expect("the router answers")
}

async fn assert_alias_rejections(application: &Router, uri: &str) {
    for rejected in &REJECTED_CREDENTIALS {
        let response = alias_answer(application, uri, rejected.bearer).await;
        assert_eq!(response.status(), rejected.status);
        let body = body_json(response).await;
        assert_eq!(
            body.pointer("/error/message").and_then(JsonValue::as_str),
            Some(rejected.message)
        );
        assert_eq!(
            body.pointer("/error/type").and_then(JsonValue::as_str),
            Some(rejected.error_type)
        );
        let expected_param = rejected.param.map_or(JsonValue::Null, JsonValue::from);
        assert_eq!(body.pointer("/error/param").cloned(), Some(expected_param));
        assert_eq!(
            body.pointer("/error/code").and_then(JsonValue::as_str),
            Some(rejected.code)
        );
    }
}
