#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_config::sections::settings::JsonValue;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_metadata::record_scan_id;
use betterlite_guardrails::guardrail_startup::from_config::start_from_config;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Captured;
use betterlite_http_fixture::server::serve_each;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;
use serde::Deserialize;
use tokio::task::JoinSet;
use tower::ServiceExt as _;
use uuid::Uuid;

use crate::api::audio_routes::calls::ServedTranscription;
use crate::app::callbacks::start;
use crate::app::tests::started_state;
use crate::routes::tests::router;

const FORM: &str = concat!(
    "--voice\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nwhisper\r\n",
    "--voice\r\nContent-Disposition: form-data; name=\"response_format\"\r\n\r\njson\r\n",
    "--voice\r\nContent-Disposition: form-data; name=\"file\"; filename=\"sample.wav\"\r\n",
    "Content-Type: audio/wav\r\n\r\nRIFF-audio\r\n--voice--\r\n"
);
const TRANSCRIPT: &str = r#"{"text":"private","usage":{"type":"duration","seconds":1}}"#;
const CHAIN: [&str; 2] = ["first", "second"];
const SCAN_METADATA: &str = r#"[{"guardrail":"prisma","stage":"post_call","provider":"panw_prisma_airs","scan_id":"scan-1"}]"#;

#[derive(Deserialize)]
struct Scan {
    litellm_trace_id: String,
    texts: Vec<String>,
}

async fn guarded_router(address: SocketAddr, input_enabled: bool, selected: &[&str]) -> Router {
    let names = selected.join(", ");
    let source = format!(
        "general_settings: {{master_key: sk-master}}
model_list:
  - model_name: whisper
    litellm_params:
      model: openai/whisper-1
      api_key: sk-audio
      api_base: http://{address}/v1
      guardrails: [{names}]
guardrails:
  - guardrail_name: input
    litellm_params: {{guardrail: generic_guardrail_api, mode: pre_call, default_on: {input_enabled}, api_base: 'http://{address}', api_key: sk-input}}
  - guardrail_name: first
    litellm_params: {{guardrail: generic_guardrail_api, mode: post_call, api_base: 'http://{address}', api_key: sk-first}}
  - guardrail_name: second
    litellm_params: {{guardrail: generic_guardrail_api, mode: post_call, api_base: 'http://{address}', api_key: sk-second}}
  - guardrail_name: prisma
    litellm_params: {{guardrail: panw_prisma_airs, mode: post_call, api_base: 'http://{address}', api_key: sk-prisma, profile_name: profile}}"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .unwrap();
    let state = started_state(&config).await;
    start_from_config(
        &state.shared.guardrails.runtime,
        &config.sections.guardrail_params,
    )
    .await
    .unwrap();
    start(&state).await.unwrap();
    router(state, Router::new(), Router::new())
}

async fn transcribe(
    answers: &[&str],
    status: StatusCode,
    input_enabled: bool,
    selected: &[&str],
) -> (HeaderMap, JsonValue, Vec<Captured>) {
    let responses = answers
        .iter()
        .map(|body| reply("200 OK", &[("content-type", "application/json")], body))
        .collect();
    let upstream = serve_each(responses).unwrap();
    let app = guarded_router(upstream.address, input_enabled, selected).await;
    let request = Request::post("/v1/audio/transcriptions")
        .header("authorization", "Bearer sk-master")
        .header("content-type", "multipart/form-data; boundary=voice")
        .header("x-litellm-call-id", "transcription-call")
        .body(Body::from(FORM))
        .unwrap();
    let (parts, stream) = app.oneshot(request).await.unwrap().into_parts();
    let bytes = to_bytes(stream, 0x0001_0000).await.unwrap();
    assert_eq!(parts.status, status, "{bytes:?}");
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || upstream.finish());
    let sent = tasks.join_next().await.unwrap().unwrap().unwrap();
    (parts.headers, serde_json::from_slice(&bytes).unwrap(), sent)
}

#[tokio::test]
async fn scans_share_generated_trace() {
    let answers = [
        TRANSCRIPT,
        r#"{"action":"GUARDRAIL_INTERVENED","texts":["masked"]}"#,
        r#"{"action":"NONE"}"#,
    ];
    let (headers, body, sent) = transcribe(&answers, StatusCode::OK, true, &CHAIN).await;
    let first: Scan = serde_json::from_str(&sent[1].body).unwrap();
    let second: Scan = serde_json::from_str(&sent[2].body).unwrap();
    let trace = Uuid::parse_str(&first.litellm_trace_id).unwrap();
    assert_eq!(trace.get_version_num(), 4_usize);
    assert_eq!(first.litellm_trace_id, second.litellm_trace_id);
    assert_eq!(first.texts, ["private"]);
    assert_eq!(second.texts, ["masked"]);
    assert_eq!(body["text"], "masked");
    let usage = serde_json::from_str::<JsonValue>(r#"{"type":"duration","seconds":1.0}"#).unwrap();
    assert_eq!(body["usage"], usage);
    assert_eq!(
        headers["x-litellm-applied-guardrails"],
        "input,first,second"
    );
}

#[rstest]
#[case::fractional(r#"{"text":"private","usage":{"type":"duration","seconds":1.5}}"#)]
#[case::tokens(concat!(
    r#"{"text":"private","usage":{"type":"tokens","input_tokens":3,"output_tokens":1,"total_tokens":4,"#,
    r#""input_token_details":{"audio_tokens":2,"text_tokens":1}}}"#
))]
#[tokio::test]
async fn preserves_other_usage(#[case] transcript: &str) {
    let (_, body, _) = transcribe(&[transcript], StatusCode::OK, false, &[]).await;
    assert_eq!(body, serde_json::from_str::<JsonValue>(transcript).unwrap());
}

#[tokio::test]
async fn post_only_keeps_names_local() {
    let answers = [
        TRANSCRIPT,
        r#"{"action":"GUARDRAIL_INTERVENED","texts":["masked"]}"#,
        r#"{"action":"GUARDRAIL_INTERVENED","texts":["filtered"]}"#,
    ];
    let (headers, body, sent) = transcribe(&answers, StatusCode::OK, false, &CHAIN).await;
    let second: Scan = serde_json::from_str(&sent[2].body).unwrap();
    assert_eq!(second.texts, ["masked"]);
    assert_eq!(body["text"], "filtered");
    assert!(!headers.contains_key("x-litellm-applied-guardrails"));
}

#[tokio::test]
async fn second_scan_blocks_rewrite() {
    let answers = [
        TRANSCRIPT,
        r#"{"action":"GUARDRAIL_INTERVENED","texts":["masked"]}"#,
        r#"{"action":"BLOCKED","blocked_reason":"restricted transcript"}"#,
    ];
    let (headers, body, sent) = transcribe(&answers, StatusCode::BAD_REQUEST, true, &CHAIN).await;
    let second: Scan = serde_json::from_str(&sent[2].body).unwrap();
    assert_eq!(second.texts, ["masked"]);
    assert_eq!(body["error"]["message"], "restricted transcript");
    assert_eq!(body["error"]["code"], "400");
    assert_eq!(headers["x-litellm-call-id"], "transcription-call");
}

#[rstest]
#[case::post_only(false)]
#[case::shared(true)]
#[tokio::test]
async fn prisma_scan_headers(#[case] input_enabled: bool) {
    let answers = [
        TRANSCRIPT,
        r#"{"action":"allow","category":"benign","scan_id":"scan-1","report_id":"Rscan-1","profile_name":"profile","tr_id":"transcription-call"}"#,
    ];
    let (headers, body, sent) =
        transcribe(&answers, StatusCode::OK, input_enabled, &["prisma"]).await;
    let scan: JsonValue = serde_json::from_str(&sent[1].body).unwrap();
    assert_eq!(scan["contents"][0_usize]["response"], "private");
    assert_eq!(body["text"], "private");
    if input_enabled {
        assert_eq!(headers["x-litellm-guardrail-scan-id"], "scan-1");
        assert_eq!(headers["x-litellm-guardrail-scan-metadata"], SCAN_METADATA);
    } else {
        assert!(!headers.contains_key("x-litellm-guardrail-scan-id"));
        assert!(!headers.contains_key("x-litellm-guardrail-scan-metadata"));
        assert!(!headers.contains_key("x-litellm-applied-guardrails"));
    }
}

#[rstest]
#[case::ordinary(
    "metadata",
    true,
    r#"{"metadata":{"user":"alice"}}"#,
    r#"{"metadata":{"user":"alice","applied_guardrails":["a,b","c"]}}"#
)]
#[case::internal(
    "litellm_metadata",
    true,
    r#"{"metadata":{"user":"alice"},"litellm_metadata":{"team":"blue"}}"#,
    r#"{"metadata":{"user":"alice"},"litellm_metadata":{"team":"blue","applied_guardrails":["a,b","c"]}}"#
)]
#[case::local(
    "litellm_metadata",
    false,
    r#"{"metadata":{"user":"alice"}}"#,
    r#"{"metadata":{"user":"alice"}}"#
)]
#[case::absent("metadata", false, "{}", "{}")]
#[case::null(
    "litellm_metadata",
    false,
    r#"{"litellm_metadata":null}"#,
    r#"{"litellm_metadata":null}"#
)]
fn merges_only_scanned_names(
    #[case] source: &str,
    #[case] shared: bool,
    #[case] before: &str,
    #[case] after: &str,
) {
    let mut served = ServedTranscription {
        response: serde_json::from_str(TRANSCRIPT).unwrap(),
        additional_headers: serde_json::from_str(r#"{"x-provider":"kept"}"#).unwrap(),
        model_id: "whisper".to_owned(),
        api_base: String::new(),
        cache_key: None,
    };
    let mut data: JsonObject = serde_json::from_str(before).unwrap();
    served.merge_applied_guardrails(&mut data);
    assert_eq!(data, serde_json::from_str::<JsonObject>(before).unwrap());
    let fields = serde_json::from_str(r#"{"applied_guardrails":["a,b","c"]}"#).unwrap();
    let mut scanned = serde_json::from_str::<Object>(before).unwrap();
    scanned.insert(source.to_owned(), fields);
    record_scan_id(
        &mut scanned,
        Some("scan-1"),
        Some("prisma"),
        "panw_prisma_airs",
        GuardrailEventHooks::PostCall,
    );
    served.add_guardrail_headers(scanned, &data).unwrap();
    served.merge_applied_guardrails(&mut data);
    assert_eq!(data, serde_json::from_str::<JsonObject>(after).unwrap());
    let headers = served.additional_headers;
    assert_eq!(headers["x-provider"], Json::Text("kept".to_owned()));
    let id = shared.then(|| Json::Text("scan-1".to_owned()));
    let metadata = shared.then(|| Json::Text(SCAN_METADATA.to_owned()));
    assert_eq!(headers.get("x-litellm-guardrail-scan-id"), id.as_ref());
    assert_eq!(
        headers.get("x-litellm-guardrail-scan-metadata"),
        metadata.as_ref()
    );
    assert!(!headers.contains_key("x-litellm-applied-guardrails"));
}
