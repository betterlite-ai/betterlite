#![cfg(test)]

use std::path::{Path, PathBuf};
use std::{fs, io, str::from_utf8};

use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::SecretString;
use serde_json::Value;
use uuid::Uuid;

use super::{
    EdenAiTranscriptionError, FAMILY, PlanInput, SUPPORTED_PARAMS, TransformInput, form_fields,
    plan, transform_request, transform_response,
};
use crate::api::audio_file_input::{AudioFile, AudioTuple, AuthorizedAudioFiles, TupleContent};
use crate::api::transcription_contract::{
    AudioTranscriptionFile, AudioTranscriptionFileValue, AudioTranscriptionFiles,
};
use crate::edenai_chat::chunk_parser;
use crate::edenai_common::{EDENAI_API_BASE, EdenAiEnv, RESPONSE_COST_HEADER, get_error_class};
use crate::edenai_videos::usage_with_reported_cost;
use crate::openai_base_config::Headers;
use crate::transcription::config::map_openai_params;

fn key(text: &str) -> SecretString {
    SecretString::from(text.to_owned())
}

fn environment(api_key: Option<&str>, api_base: Option<&str>) -> EdenAiEnv {
    EdenAiEnv {
        api_key: api_key.map(key),
        api_base: api_base.map(str::to_owned),
        global_api_key: None,
    }
}

fn caller_headers(pairs: &[(&str, &str)]) -> Headers {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn json(text: &str) -> Json {
    serde_json::from_str(text).expect("the JSON fixture")
}

fn params(pairs: &[(&str, Json)]) -> IndexMap<String, Json> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect()
}

struct MemoryFiles;

impl AuthorizedAudioFiles for MemoryFiles {
    fn read(&self, _path: &Path) -> io::Result<Vec<u8>> {
        Ok(b"path-audio".to_vec())
    }

    fn open(&self, _path: &Path) -> io::Result<Box<dyn io::Read + Send>> {
        Err(io::Error::new(io::ErrorKind::NotFound, "no such file"))
    }
}

#[test]
fn supported_params_are_the_whisper_list() {
    assert_eq!(
        SUPPORTED_PARAMS,
        [
            "language",
            "prompt",
            "response_format",
            "temperature",
            "timestamp_granularities"
        ]
    );
}

#[test]
fn map_openai_params_keeps_only_the_whisper_keys_in_order() {
    let mapped = map_openai_params(
        FAMILY,
        &params(&[
            ("model", json(r#""whisper-1""#)),
            ("language", json(r#""en""#)),
            ("unknown", json("1")),
            ("response_format", json(r#""json""#)),
        ]),
    );
    assert_eq!(
        mapped,
        params(&[
            ("language", json(r#""en""#)),
            ("response_format", json(r#""json""#)),
        ])
    );
}

#[test]
fn form_fields_hold_the_optional_params_then_the_model() {
    let optional = params(&[("temperature", Json::Null), ("language", json(r#""en""#))]);
    let fields = form_fields("m", &optional);
    assert_eq!(
        fields.keys().map(String::as_str).collect::<Vec<_>>(),
        ["temperature", "language", "model"]
    );
    assert_eq!(
        form_fields(
            "whisper-1",
            &params(&[
                ("language", json(r#""en""#)),
                ("prompt", json(r#""a phrase""#)),
            ])
        ),
        params(&[
            ("language", json(r#""en""#)),
            ("prompt", json(r#""a phrase""#)),
            ("model", json(r#""whisper-1""#)),
        ])
    );
}

#[test]
fn form_fields_apply_extra_body_after_the_optional_params() {
    assert_eq!(
        form_fields(
            "m",
            &params(&[
                ("language", json(r#""en""#)),
                (
                    "extra_body",
                    json(r#"{"temperature": 0.1, "language": "fr"}"#)
                ),
            ])
        ),
        params(&[
            ("language", json(r#""fr""#)),
            ("temperature", json("0.1")),
            ("model", json(r#""m""#)),
        ])
    );
}

#[test]
fn form_fields_drop_an_extra_body_that_is_not_an_object() {
    assert_eq!(
        form_fields(
            "m",
            &params(&[
                ("extra_body", json(r#""not a mapping""#)),
                ("language", json(r#""en""#)),
            ])
        ),
        params(&[("language", json(r#""en""#)), ("model", json(r#""m""#)),])
    );
}

#[test]
fn form_fields_drop_an_extra_body_key_inside_the_mapping_and_at_the_top() {
    assert_eq!(
        form_fields(
            "m",
            &params(&[
                ("language", json(r#""en""#)),
                ("extra_body", json(r#"{"extra_body": 1, "temperature": 2}"#)),
            ])
        ),
        params(&[
            ("language", json(r#""en""#)),
            ("temperature", json("2")),
            ("model", json(r#""m""#)),
        ])
    );
}

#[test]
fn form_fields_let_the_model_override_a_plain_and_a_nested_value() {
    assert_eq!(
        form_fields(
            "chosen",
            &params(&[
                ("model", json(r#""plain""#)),
                ("extra_body", json(r#"{"model": "nested"}"#)),
            ])
        ),
        params(&[("model", json(r#""chosen""#))])
    );
}

#[test]
fn form_fields_with_no_response_format_send_none() {
    let fields = form_fields("m", &params(&[("language", json(r#""en""#))]));
    assert!(
        !fields
            .iter()
            .any(|(name, _value)| name == "response_format")
    );
}

#[test]
fn plan_uses_the_eden_path_with_no_content_type() {
    let env = environment(Some("environment"), None);
    let headers = caller_headers(&[("x-trace", "1")]);
    let planned = plan(&PlanInput {
        model: "m",
        headers: &headers,
        api_key: Some(&key("explicit")),
        api_base: Some("https://proxy.example/v3/"),
        env: &env,
    })
    .unwrap();
    assert_eq!(planned.url, "https://proxy.example/v3/audio/transcriptions");
    assert_eq!(
        planned.headers.get("Authorization").map(String::as_str),
        Some("Bearer explicit")
    );
    assert_eq!(
        planned.headers.get("x-trace").map(String::as_str),
        Some("1")
    );
    assert!(
        !planned
            .headers
            .keys()
            .any(|name| name.eq_ignore_ascii_case("content-type"))
    );
}

#[test]
fn plan_reads_the_environment_key_and_base() {
    let env = environment(Some("environment"), Some("https://gateway.example/v3"));
    let planned = plan(&PlanInput {
        model: "m",
        headers: &Headers::new(),
        api_key: None,
        api_base: None,
        env: &env,
    })
    .unwrap();
    assert_eq!(
        planned.url,
        "https://gateway.example/v3/audio/transcriptions"
    );
    assert_eq!(
        planned.headers.get("Authorization").map(String::as_str),
        Some("Bearer environment")
    );
}

#[test]
fn plan_uses_the_default_base_without_any_base() {
    let env = environment(Some("key"), None);
    let planned = plan(&PlanInput {
        model: "m",
        headers: &Headers::new(),
        api_key: None,
        api_base: None,
        env: &env,
    })
    .unwrap();
    assert_eq!(
        planned.url,
        format!("{EDENAI_API_BASE}/audio/transcriptions")
    );
}

#[test]
fn plan_without_a_key_is_the_missing_key_error() {
    let env = environment(None, None);
    let Err(error) = plan(&PlanInput {
        model: "m",
        headers: &Headers::new(),
        api_key: None,
        api_base: None,
        env: &env,
    }) else {
        panic!("a missing key must fail");
    };
    assert!(matches!(&error, EdenAiTranscriptionError::MissingKey(_)));
    assert_eq!(error.status_code(), 401);
}

#[test]
fn transform_request_sends_bytes_as_the_named_file_part() {
    let optional = params(&[("language", json(r#""en""#))]);
    let request = transform_request(
        &TransformInput {
            model: "whisper-1",
            optional_params: &optional,
        },
        AudioFile::Bytes(b"audio-bytes"),
        &MemoryFiles,
    )
    .unwrap();
    assert_eq!(request.content_type, None);
    assert_eq!(
        request.data,
        params(&[
            ("language", json(r#""en""#)),
            ("model", json(r#""whisper-1""#)),
        ])
    );
    let files: AudioTranscriptionFiles = request.files.unwrap();
    assert_eq!(
        files.get("file"),
        Some(&AudioTranscriptionFileValue::File(AudioTranscriptionFile {
            filename: String::from("audio.wav"),
            content: b"audio-bytes".to_vec(),
            content_type: String::from("audio/wav"),
        }))
    );
}

#[test]
fn transform_request_keeps_a_tuple_filename_and_its_content_type() {
    let optional = IndexMap::new();
    let request = transform_request(
        &TransformInput {
            model: "m",
            optional_params: &optional,
        },
        AudioFile::Tuple(AudioTuple {
            filename: "clip.wav",
            content: Some(TupleContent::Bytes(b"tuple-bytes")),
        }),
        &MemoryFiles,
    )
    .unwrap();
    let files = request.files.unwrap();
    let Some(AudioTranscriptionFileValue::File(uploaded)) = files.get("file") else {
        panic!("the file part is unnamed");
    };
    assert_eq!(uploaded.filename, "clip.wav");
    assert_eq!(uploaded.content_type, "audio/wav");
    assert_eq!(uploaded.content, b"tuple-bytes");
}

#[test]
fn transform_request_reads_a_path_through_the_authorized_files() {
    let optional = IndexMap::new();
    let request = transform_request(
        &TransformInput {
            model: "m",
            optional_params: &optional,
        },
        AudioFile::Path(Path::new("uploads/voice.wav")),
        &MemoryFiles,
    )
    .unwrap();
    let files = request.files.unwrap();
    let Some(AudioTranscriptionFileValue::File(uploaded)) = files.get("file") else {
        panic!("the file part is unnamed");
    };
    assert_eq!(uploaded.filename, "voice.wav");
    assert_eq!(uploaded.content_type, "audio/wav");
    assert_eq!(uploaded.content, b"path-audio");
}

#[test]
fn transform_request_rejects_a_bare_string_with_the_audio_status() {
    let optional = IndexMap::new();
    let error = transform_request(
        &TransformInput {
            model: "m",
            optional_params: &optional,
        },
        AudioFile::Text("clip.wav"),
        &MemoryFiles,
    )
    .unwrap_err();
    assert!(matches!(&error, EdenAiTranscriptionError::Audio(_)));
    assert_eq!(error.status_code(), 400);
}

#[rstest]
#[case::missing(None)]
#[case::plain_text(Some("text/plain"))]
#[case::other_case(Some("Application/JSON"))]
#[case::other_type(Some("application/x-json"))]
fn transform_response_without_json_content_is_the_body_text(#[case] content_type: Option<&str>) {
    let reply = transform_response(b"a transcript", content_type).unwrap();
    assert_eq!(reply.response.text.as_deref(), Some("a transcript"));
    assert!(reply.response.extra.is_empty());
    assert!(reply.hidden_params.is_empty());
}

#[test]
fn transform_response_refuses_invalid_utf8_in_the_text_path() {
    let error = transform_response(b"text\xff", Some("text/plain")).unwrap_err();
    assert!(matches!(&error, EdenAiTranscriptionError::Decode(_)));
    assert_eq!(error.status_code(), 502);
}

#[rstest]
#[case::status(br#"{"error":{"code":429,"message":"slow down"}}"#, 429)]
#[case::default_status(br#"{"error":{"message":"slow down"}}"#, 422)]
fn json_transcription_raises_error(#[case] body: &[u8], #[case] status: u16) {
    let error = transform_response(body, Some("application/json")).unwrap_err();
    assert_eq!(error.status_code(), status);
    assert_eq!(error.to_string(), "slow down");
}

#[test]
fn json_transcription_ignores_empty_error() {
    let reply =
        transform_response(br#"{"text":"hello","error":{}}"#, Some("application/json")).unwrap();
    assert_eq!(reply.response.text.as_deref(), Some("hello"));
}

#[test]
fn transform_response_reads_the_json_body_with_the_cost() {
    let body =
        br#"{"text":"hello","language":"en","task":"transcribe","duration":1.5,"cost":0.25}"#;
    let reply = transform_response(body, Some("application/json; charset=utf-8")).unwrap();
    assert_eq!(reply.response.text.as_deref(), Some("hello"));
    assert_eq!(
        reply.response.extra.get("language"),
        Some(&Value::String(String::from("en")))
    );
    assert_eq!(
        reply.response.extra.get("task"),
        Some(&Value::String(String::from("transcribe")))
    );
    assert_eq!(
        reply.response.extra.get("duration"),
        Some(&Value::from(1.5_f64))
    );
    assert_eq!(reply.response.extra.get("cost"), None);
    let additional: Value =
        serde_json::to_value(reply.hidden_params.get("additional_headers").unwrap()).unwrap();
    assert_eq!(additional[RESPONSE_COST_HEADER], Value::from(0.25_f64));
}

#[test]
fn transform_response_keeps_a_typed_usage_and_drops_an_unknown_one() {
    let typed = br#"{"text":"hi","usage":{"type":"duration","seconds":2}}"#;
    let reply = transform_response(typed, Some("application/json")).unwrap();
    assert_eq!(
        reply.response.extra.get("usage"),
        Some(&Value::Object(
            [
                (String::from("seconds"), Value::from(2_i32)),
                (
                    String::from("type"),
                    Value::String(String::from("duration"))
                ),
            ]
            .into_iter()
            .collect()
        ))
    );
    let unknown = br#"{"text":"hi","usage":{"type":"images","count":2}}"#;
    let other_reply = transform_response(unknown, Some("application/json")).unwrap();
    assert_eq!(other_reply.response.extra.get("usage"), None);
}

#[test]
fn transform_response_drops_a_null_declared_field() {
    let body = br#"{"text":"hi","language":null,"segments":null}"#;
    let reply = transform_response(body, Some("application/json")).unwrap();
    assert_eq!(reply.response.text.as_deref(), Some("hi"));
    assert!(reply.response.extra.is_empty());
}

#[test]
fn transform_response_without_a_cost_leaves_hidden_params_empty() {
    let body = br#"{"text":"hi"}"#;
    let reply = transform_response(body, Some("application/json")).unwrap();
    assert!(reply.hidden_params.is_empty());
}

#[test]
fn transform_response_reads_the_cost_through_the_header_alias() {
    let body = br#"{"text":"hi","x-edenai-cost":0.5}"#;
    let reply = transform_response(body, Some("application/json")).unwrap();
    let additional: Value =
        serde_json::to_value(reply.hidden_params.get("additional_headers").unwrap()).unwrap();
    assert_eq!(additional[RESPONSE_COST_HEADER], Value::from(0.5_f64));
}

#[rstest]
#[case::invalid(br#"{"text":"#)]
#[case::array(b"[1, 2]")]
#[case::text_value(br#""plain""#)]
fn transform_response_rejects_a_json_body_that_is_not_an_object(#[case] body: &[u8]) {
    let error = transform_response(body, Some("application/json")).unwrap_err();
    assert!(matches!(&error, EdenAiTranscriptionError::Decode(_)));
    assert_eq!(error.status_code(), 502);
    assert!(error.to_string().contains("audio/transcriptions"));
}

#[test]
fn transform_response_maps_a_decode_failure_to_the_upstream_status() {
    let body = br#"{"text":"hi","usage":[1]}"#;
    let error = transform_response(body, Some("application/json")).unwrap_err();
    assert!(matches!(&error, EdenAiTranscriptionError::Decode(_)));
    assert_eq!(error.status_code(), 502);
}

#[test]
fn get_error_class_carries_the_reply_headers() {
    let headers = caller_headers(&[("x-request-id", "1")]);
    let error = get_error_class("slow down", 429, Some(&headers));
    assert_eq!(error.status_code, 429);
    assert_eq!(error.message, "slow down");
    assert_eq!(
        error.headers.get("x-request-id").map(String::as_str),
        Some("1")
    );
}

#[rstest]
fn replays_the_edenai_media_reply_corpus(
    #[files("fuzz/corpus/edenai_media_reply/*")] path: PathBuf,
) {
    let data = fs::read(path).unwrap();
    let mut parts = data.splitn(2, |byte| *byte == b'\n');
    let header = parts.next().unwrap();
    let body = parts.next().unwrap_or_default();
    let content_type = from_utf8(header).ok();
    let _transcription = transform_response(body, content_type);
    let _usage = usage_with_reported_cost(None, body);
    let _stream = serde_json::from_slice(body).map(|chunk| chunk_parser(&chunk, Uuid::nil, || 0));
}
