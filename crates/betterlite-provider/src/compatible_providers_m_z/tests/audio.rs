#![cfg(test)]

use super::deployment;
use crate::compatible_providers_m_z::audio::{AudioCall, AudioError, dispatch, select, transcribe};
use crate::operation::OperationError;
use betterlite_context::media_config_selection::audio_transcription::{
    AudioTranscriptionConfigTag as Tag, select_transcription_config,
};
use betterlite_core::api::transcription_call::dispatch::TranscriptionAnswer;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::audio_file_input::ProcessedAudioFile;
use betterlite_openai::transcription::transport::TranscriptionTransport;
use http::{HeaderMap, HeaderValue, Method};
use rstest::rstest;
use std::future::{Future, ready};
use std::time::Duration;
use uuid::Uuid;

pub(super) struct Recorder {
    pub(super) status: u16,
    pub(super) authorization: &'static str,
}

impl TranscriptionTransport for Recorder {
    fn send(
        &self,
        request: OutboundRequest,
    ) -> impl Future<Output = Result<UpstreamResponse, TransportError>> + Send {
        assert_eq!(
            request.url.as_str(),
            "https://audio.test/v1/audio/transcriptions"
        );
        assert_eq!(request.method, Method::POST);
        assert!(request.query.is_empty());
        assert_eq!(request.headers["authorization"], self.authorization);
        assert!(request.headers["authorization"].is_sensitive());
        assert_eq!(request.headers["accept"], "application/json");
        assert_eq!(request.deadline, Duration::from_secs(8));
        assert_upload(&request.body);
        let mut headers = HeaderMap::new();
        headers.insert("content-type", HeaderValue::from_static("application/json"));
        ready(Ok(UpstreamResponse {
            status: self.status,
            headers,
            body: br#"{"transcript":"hello","seconds":3,"language":"en"}"#.to_vec(),
        }))
    }
}

fn assert_upload(body: &RequestBody) {
    let RequestBody::Multipart { boundary, parts } = body else {
        panic!("expected an audio upload");
    };
    assert_eq!(
        Uuid::parse_str(boundary).unwrap().simple().to_string(),
        boundary.as_str()
    );
    assert_eq!(parts.len(), 5);
    let fields = [
        ("model", "whisper"),
        ("language", "en"),
        ("timestamp_granularities", "word"),
        ("timestamp_granularities", "segment"),
    ];
    for (part, (name, value)) in parts.iter().zip(fields) {
        assert_eq!(part.name, name);
        assert_eq!(part.data, value.as_bytes());
    }
    assert_eq!(parts[4].name, "file");
    assert_eq!(parts[4].data, b"RIFF");
    assert_eq!(parts[4].file_name.as_deref(), Some("clip.wav"));
    assert_eq!(parts[4].content_type.as_deref(), Some("audio/wav"));
}

pub(super) fn clip() -> ProcessedAudioFile {
    ProcessedAudioFile {
        filename: String::from("clip.wav"),
        content_type: String::from("audio/wav"),
        file_content: b"RIFF".to_vec(),
    }
}

pub(super) fn input(file: &ProcessedAudioFile) -> AudioCall<'_> {
    AudioCall {
        file,
        params: serde_json::from_str(
            r#"{"language":"en","timestamp_granularities":["word","segment"],"unrelated":true}"#,
        )
        .unwrap(),
        boundary: Uuid::nil(),
    }
}

#[rstest]
#[case::ovh(ProviderId::Ovhcloud, "OVHCLOUD_API_KEY", "hello")]
#[case::scaleway(ProviderId::Scaleway, "SCW_SECRET_KEY", "")]
#[tokio::test]
async fn selected_audio_config_sends_and_decodes_the_provider_form(
    #[case] provider: ProviderId,
    #[case] variable: &str,
    #[case] expected: &str,
) {
    let catalog = ModelCatalog::default();
    let tag = select_transcription_config("whisper", provider, &catalog, &catalog).unwrap();
    let selected = deployment(
        "",
        &[(variable, "env-key")],
        r#"{"model":"whisper","api_base":"https://audio.test/v1/","timeout":8}"#,
    );
    let transport = Recorder {
        status: 200,
        authorization: "Bearer env-key",
    };
    let (reply, hidden) = transcribe(tag, &selected, &input(&clip()), &transport)
        .await
        .unwrap();
    assert_eq!(reply.response.text.as_deref(), Some(expected));
    assert_eq!(
        reply.response.extra.contains_key("language"),
        provider == ProviderId::Scaleway
    );
    assert_eq!(
        hidden.contains_key("duration"),
        provider == ProviderId::Ovhcloud
    );
    assert_eq!(
        reply.provider_headers.headers["content-type"],
        "application/json"
    );
}

#[tokio::test]
async fn preserves_audio_provider_errors_and_explicit_key() {
    let selected = deployment(
        "",
        &[("SCW_SECRET_KEY", "env-key")],
        r#"{"model":"whisper","api_key":"explicit","api_base":"https://audio.test/v1","timeout":8}"#,
    );
    let transport = Recorder {
        status: 503,
        authorization: "Bearer explicit",
    };
    let error = transcribe(Tag::Scaleway, &selected, &input(&clip()), &transport)
        .await
        .unwrap_err();
    assert!(
        matches!(error, AudioError::Operation(OperationError::Provider { response }) if response.status == 503)
    );
}

#[tokio::test]
async fn rejects_unrelated_audio_tags_and_missing_scaleway_credentials() {
    let selected = deployment("", &[], r#"{"model":"whisper"}"#);
    let transport = Recorder {
        status: 200,
        authorization: "unused",
    };
    let error = transcribe(Tag::Scaleway, &selected, &input(&clip()), &transport)
        .await
        .unwrap_err();
    assert!(matches!(error, AudioError::Scaleway(source) if source.status_code == 401));
    let unsupported = transcribe(Tag::OpenAIWhisper, &selected, &input(&clip()), &transport)
        .await
        .unwrap_err();
    assert!(matches!(unsupported, AudioError::Unsupported));
}

#[rstest]
#[case::ovh("ovhcloud/whisper", Some(Tag::OVHCloud))]
#[case::scaleway("scaleway/whisper", Some(Tag::Scaleway))]
#[case::studio("gemini/whisper", None)]
#[case::openai("openai/whisper-1", None)]
#[case::deepgram("deepgram/nova", None)]
#[case::bare("whisper", None)]
#[case::unknown("other/whisper", None)]
fn selects_only_the_two_audio_providers(#[case] model: &str, #[case] expected: Option<Tag>) {
    assert_eq!(select(model, &ModelCatalog::default()), expected);
}

#[rstest]
#[case::ovh(Tag::OVHCloud, 200, "hello")]
#[case::scaleway(Tag::Scaleway, 200, "")]
#[case::auth(Tag::Scaleway, 401, "")]
#[case::throttled(Tag::OVHCloud, 429, "throttling_error")]
#[case::internal(Tag::Scaleway, 500, "internal_server_error")]
#[case::unavailable(Tag::Scaleway, 503, "")]
#[case::bad_request(Tag::OVHCloud, 400, "")]
#[tokio::test]
async fn gateway_audio_reply_and_provider_error_fields(
    #[case] tag: Tag,
    #[case] status: u16,
    #[case] expected: &str,
) {
    let selected = deployment(
        "",
        &[],
        r#"{"model":"whisper","api_key":"explicit","api_base":"https://audio.test/v1","timeout":8}"#,
    );
    let transport = Recorder {
        status,
        authorization: "Bearer explicit",
    };
    let data = serde_json::from_str(
        r#"{"model":"public","language":"en","timestamp_granularities":["word","segment"],"unrelated":true}"#,
    )
    .unwrap();
    let answer = dispatch(tag, &selected, &data, &clip(), &transport).await;
    if status == 200 {
        let TranscriptionAnswer::Reply(reply) = answer.unwrap() else {
            panic!("expected a transcription");
        };
        assert_eq!(reply.response.text.as_deref(), Some(expected));
        assert_eq!(
            reply.provider_headers.headers["content-type"],
            "application/json"
        );
    } else {
        let Err(error) = answer else {
            panic!("expected provider error");
        };
        assert_eq!(error.param, None);
        assert_eq!(error.code, status.to_string());
        assert_eq!(error.error_type, expected);
    }
}

enum FailedUpload {
    MalformedJson(u16),
    Closed,
    InvalidUrl,
}

impl TranscriptionTransport for FailedUpload {
    fn send(
        &self,
        _request: OutboundRequest,
    ) -> impl Future<Output = Result<UpstreamResponse, TransportError>> + Send {
        ready(match self {
            Self::MalformedJson(status) => {
                let mut headers = HeaderMap::new();
                headers.insert("content-type", HeaderValue::from_static("application/json"));
                Ok(UpstreamResponse {
                    status: *status,
                    headers,
                    body: b"{".to_vec(),
                })
            }
            Self::Closed => Err(TransportError::Closed),
            Self::InvalidUrl => panic!("invalid URL reached the transport"),
        })
    }
}

#[rstest]
#[case::ovh(Tag::OVHCloud, FailedUpload::MalformedJson(200))]
#[case::scaleway(Tag::Scaleway, FailedUpload::MalformedJson(200))]
#[case::below_error_status(Tag::OVHCloud, FailedUpload::MalformedJson(399))]
#[case::transport(Tag::Scaleway, FailedUpload::Closed)]
#[case::url(Tag::OVHCloud, FailedUpload::InvalidUrl)]
#[tokio::test]
async fn local_audio_failures_have_a_null_type_and_code_500(
    #[case] tag: Tag,
    #[case] failure: FailedUpload,
) {
    let mut selected = deployment("", &[], r#"{"model":"whisper","api_key":"explicit"}"#);
    if matches!(failure, FailedUpload::InvalidUrl) {
        selected.api_base = String::from("relative/path");
    }
    let Err(error) = dispatch(tag, &selected, &JsonObject::new(), &clip(), &failure).await else {
        panic!("expected transcription failure");
    };
    assert_eq!(error.code, "500");
    assert!(error.error_type.is_empty());
    assert_eq!(error.param, None);
}
