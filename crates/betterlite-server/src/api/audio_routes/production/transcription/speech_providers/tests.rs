#![cfg(test)]

#[path = "tests/dispatch.rs"]
mod dispatch_tests;

use std::collections::BTreeMap;

use super::error::{DispatchFailure, riva_failure, soniox_failure};
use super::http::http_failure;
use betterlite_core::api::riva::call::error::RivaCallError;
use betterlite_core::api::soniox::pipeline::error::PipelineError;
use betterlite_core::api::soniox::records::error::SonioxException;
use betterlite_core::api::vector_store_http_write::error::BaseLlmException;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::transcription_contract::{
    AudioTranscriptionData, AudioTranscriptionFileValue, AudioTranscriptionRequestData,
};
use betterlite_openai::openai_base_config::Object;
use betterlite_provider::api::transcription_contract::{AudioFile, AudioTranscriptionConfig as _};
use betterlite_provider::api::transcription_http::config::{
    TranscriptionHttpConfig as _, UrlInput,
};
use betterlite_provider::api::transcription_http::error::TranscriptionHttpError;
use betterlite_provider::dispatch::hosted_vllm::HostedVllmTranscription;
use http::header::CONTENT_TYPE;
use rstest::rstest;

#[test]
fn speech_providers_hosted_vllm_transcription_uses_http_contract() {
    let config = HostedVllmTranscription {
        api_key: String::from("vllm-key"),
    };
    let params: Object = serde_json::from_str(r#"{"language":"en","response_format":"json"}"#)
        .expect("the input params are an object");
    let litellm_params = Object::new();
    let url = config
        .complete_transcription_url(&UrlInput {
            api_base: Some("http://vllm"),
            api_key: None,
            model: "whisper-1",
            optional_params: &params,
            litellm_params: &litellm_params,
        })
        .expect("the configured base builds a transcription endpoint");
    assert_eq!(url, "http://vllm/v1/audio/transcriptions");

    let request = config
        .transform_audio_request(
            "whisper-1",
            &AudioFile {
                filename: "sample.wav",
                content: b"audio bytes",
                content_type: "audio/wav",
            },
            &params,
            &litellm_params,
        )
        .expect("the hosted VLLM request is transformed");
    assert_hosted_request(request);
    assert_hosted_response_formats(&config);
}

fn assert_hosted_request(request: AudioTranscriptionRequestData) {
    let AudioTranscriptionData::Object(fields) = request.data else {
        panic!("the hosted VLLM request uses multipart fields");
    };
    assert_eq!(
        fields.get("model").and_then(|value| value.as_str()),
        Some("whisper-1")
    );
    assert_eq!(
        fields.get("language").and_then(|value| value.as_str()),
        Some("en")
    );
    let files = request
        .files
        .expect("the request contains the uploaded file");
    assert_eq!(
        files.get("file"),
        Some(&AudioTranscriptionFileValue::Bytes(b"audio bytes".to_vec()))
    );
}

fn assert_hosted_response_formats(config: &HostedVllmTranscription) {
    let json_reply = config
        .transform_audio_response(&UpstreamResponse {
            status: 200,
            headers: http::HeaderMap::from_iter([(
                CONTENT_TYPE,
                http::HeaderValue::from_static("application/json"),
            )]),
            body: br#"{"text":"decoded JSON"}"#.to_vec(),
        })
        .expect("JSON response is decoded");
    assert_eq!(json_reply.text.as_deref(), Some("decoded JSON"));

    let text_reply = config
        .transform_audio_response(&UpstreamResponse {
            status: 200,
            headers: http::HeaderMap::new(),
            body: b"decoded text".to_vec(),
        })
        .expect("plain text response is decoded");
    assert_eq!(text_reply.text.as_deref(), Some("decoded text"));
}

#[test]
fn speech_providers_transcription_numeric_and_timestamp_fields() {
    use super::{granularities, temperature};
    let data: JsonObject =
        serde_json::from_str(r#"{"temperature":2,"timestamp_granularities":["word","segment"]}"#)
            .unwrap();
    assert_eq!(temperature(&data), Some(2));
    assert_eq!(
        granularities(&data),
        Some(vec![String::from("word"), String::from("segment")])
    );
    let absent = JsonObject::new();
    assert_eq!(temperature(&absent), None);
    assert_eq!(granularities(&absent), None);
}

#[test]
fn speech_providers_status_and_slug_selection() {
    use super::super::support::has_slug;
    use betterlite_core::api::transcription_call::error::TranscriptionDispatchError as _;
    assert!(has_slug("soniox/model", &["soniox", "nvidia_riva"]));
    assert!(!has_slug("other/model", &["soniox", "nvidia_riva"]));
    let failure = DispatchFailure::Provider {
        status: Some(429),
        message: String::from("rate limited"),
    };
    assert_eq!(failure.status_code(), Some(429));
    assert_eq!(DispatchFailure::Unsupported.status_code(), None);
}

#[test]
fn speech_providers_transcription_error_envelope() {
    use super::error::failure;
    use crate::api::audio_routes::calls::AudioFailure;
    use betterlite_context::media_optional_params::error::MediaParamsError;
    use betterlite_core::api::transcription_call::error::TranscriptionError;

    let unsupported: TranscriptionError<DispatchFailure> =
        TranscriptionError::Params(MediaParamsError::TranscriptionUnsupported {
            param: String::from("prompt"),
            provider: String::from("elevenlabs"),
        });
    let AudioFailure::Other(untyped) = failure(&unsupported) else {
        panic!("an unsupported param answers the proxy envelope");
    };
    assert_eq!(untyped.error_type, "None");
    assert!(untyped.param.is_none());
    assert_eq!(untyped.code, "400");

    let unbuilt: TranscriptionError<DispatchFailure> =
        TranscriptionError::Dispatch(DispatchFailure::Unsupported);
    let AudioFailure::Other(unready) = failure(&unbuilt) else {
        panic!("an unready target answers the proxy envelope");
    };
    assert_eq!(unready.code, "500");
    assert_eq!(unready.param.as_deref(), Some("None"));
}

#[tokio::test]
async fn transcription_secret_failure() {
    use super::error::failure;
    use crate::api::audio_routes::calls::AudioCallType;
    use crate::api::audio_routes::render;
    use axum::body::to_bytes;
    use betterlite_core::api::transcription_call::error::TranscriptionError;
    use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
    use betterlite_secret_managers::secret_lookup::live::error::SecretTextError;
    use std::error::Error as _;

    let dispatch = DispatchFailure::from(SecretTextError::Lookup {
        name: "EDENAI_API_BASE".to_owned(),
        source: SecretLookupError::EnvironmentVariableMissing {
            name: "private-detail".to_owned(),
        },
    });
    let cause = dispatch.source().unwrap();
    assert!(cause.is::<SecretTextError>());
    assert!(cause.source().unwrap().is::<SecretLookupError>());
    let mapped = failure(&TranscriptionError::Dispatch(dispatch));
    let response = render::failure(AudioCallType::Transcription, mapped, "call", false);
    assert_eq!(response.status().as_u16(), 500);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let body: JsonObject = serde_json::from_slice(&bytes).unwrap();
    let Some(Json::Object(error)) = body.get("error") else {
        panic!("expected a transcription error envelope");
    };
    assert_eq!(
        error.get("message"),
        Some(&Json::Text(
            "the secret EDENAI_API_BASE could not be read".to_owned()
        ))
    );
    assert_eq!(error.get("code"), Some(&Json::Text("500".to_owned())));
    assert_eq!(error.get("type"), Some(&Json::Text("None".to_owned())));
    assert_eq!(error.get("param"), Some(&Json::Text("None".to_owned())));
}

fn http_error(status: u16, synthesized: bool) -> DispatchFailure {
    let provider = BaseLlmException {
        status_code: status,
        message: String::from("provider failed"),
        headers: BTreeMap::new(),
        status_code_is_synthesized: synthesized,
    };
    http_failure(TranscriptionHttpError::Provider(provider))
}

#[rstest]
#[case::unauthorized(http_error(401, false), 401, Json::Null, Json::Null)]
#[case::rate_limited(
    http_error(429, false),
    429,
    Json::Text(String::from("throttling_error")),
    Json::Null
)]
#[case::bad_request(http_error(400, false), 400, Json::Null, Json::Null)]
#[case::no_status(
    DispatchFailure::Provider { status: None, message: String::from("provider failed") },
    500,
    Json::Text(String::from("None")),
    Json::Text(String::from("None"))
)]
#[case::server_error(
    DispatchFailure::Provider { status: Some(500), message: String::from("provider failed") },
    500, Json::Text(String::from("internal_server_error")), Json::Null
)]
#[case::upstream_500(
    http_error(500, false),
    500,
    Json::Text(String::from("internal_server_error")),
    Json::Null
)]
#[case::synthesized_500(http_error(500, true), 500, Json::Null, Json::Null)]
#[case::bad_gateway(http_error(502, false), 502, Json::Null, Json::Null)]
#[case::riva_install(
    riva_failure(&RivaCallError::Install { message: String::from("provider failed") }),
    500, Json::Text(String::from("internal_server_error")), Json::Null
)]
#[case::soniox(
    soniox_failure(&PipelineError::Provider(SonioxException {
        status_code: 500, message: String::from("provider failed"), headers: None,
    })),
    500, Json::Text(String::from("internal_server_error")), Json::Null
)]
#[tokio::test]
async fn transcription_provider_errors(
    #[case] dispatch: DispatchFailure,
    #[case] expected: u16,
    #[case] error_type: Json,
    #[case] param: Json,
) {
    use super::error::failure;
    use crate::api::audio_routes::calls::AudioCallType;
    use crate::api::audio_routes::production::provider_error::nullable_type;
    use crate::api::audio_routes::render;
    use axum::body::to_bytes;
    use betterlite_core::api::transcription_call::error::TranscriptionError;

    let source = TranscriptionError::Dispatch(dispatch);
    let rendered = render::failure(AudioCallType::Transcription, failure(&source), "call", true);
    let response = nullable_type(rendered).await;
    assert_eq!(response.status().as_u16(), expected);
    assert_eq!(response.headers().get("x-litellm-call-id").unwrap(), "call");
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let body: JsonObject = serde_json::from_slice(&bytes).unwrap();
    let Some(Json::Object(error)) = body.get("error") else {
        panic!("expected a transcription error envelope");
    };
    assert_eq!(error.get("type"), Some(&error_type));
    assert_eq!(error.get("param"), Some(&param));
    assert_eq!(error.get("code"), Some(&Json::Text(expected.to_string())));
    assert_eq!(
        error.get("litellm_call_id"),
        Some(&Json::Text(String::from("call")))
    );
    assert_eq!(
        error.get("message"),
        Some(&Json::Text(String::from("provider failed")))
    );
}

#[rstest]
#[case::success(
    200,
    r#"{"error":{"message":"ok","type":"","param":null,"code":"200"}}"#
)]
#[case::detail(422, r#"{"detail":"missing file"}"#)]
#[case::unsupported(
    400,
    r#"{"error":{"message":"bad","type":"None","param":null,"code":"400"}}"#
)]
#[case::named_param(
    400,
    r#"{"error":{"message":"bad","type":"","param":"file","code":"400"}}"#
)]
#[case::extra_fields(
    401,
    r#"{"error":{"message":"bad","type":"","param":null,"code":"401","extra":1}}"#
)]
#[tokio::test]
async fn other_audio_responses(#[case] status: u16, #[case] body: &'static str) {
    use crate::api::audio_routes::production::provider_error::nullable_type;
    use axum::body::{Body, to_bytes};
    use axum::response::Response;

    let rendered = Response::builder()
        .status(status)
        .body(Body::from(body))
        .unwrap();
    let response = nullable_type(rendered).await;
    assert_eq!(response.status().as_u16(), status);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    assert_eq!(bytes.as_ref(), body.as_bytes());
}

#[tokio::test]
async fn null_type_without_call_id() {
    use crate::api::audio_routes::production::provider_error::nullable_type;
    use axum::body::{Body, to_bytes};
    use axum::response::Response;
    use http::header::CONTENT_LENGTH;

    let raw = r#"{"error":{"message":"denied","type":"","param":null,"code":"401"}}"#;
    let rendered = Response::builder()
        .status(401_u16)
        .header(CONTENT_LENGTH, raw.len())
        .body(Body::from(raw))
        .unwrap();
    let response = nullable_type(rendered).await;
    assert!(!response.headers().contains_key(CONTENT_LENGTH));
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let body: JsonObject = serde_json::from_slice(&bytes).unwrap();
    let Some(Json::Object(error)) = body.get("error") else {
        panic!("expected a transcription error envelope");
    };
    assert_eq!(error.get("type"), Some(&Json::Null));
    assert!(!error.contains_key("litellm_call_id"));
}
