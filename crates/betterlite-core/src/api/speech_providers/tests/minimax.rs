#![cfg(test)]

use std::collections::BTreeMap;
use std::future::{Ready, ready};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::speech_call::Settings;
use betterlite_config::tls::TlsPolicy;
use betterlite_context::media_config_selection::text_to_speech::TextToSpeechConfigTag::Minimax;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::{serve, serve_each};
use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use betterlite_test_ports::refused_port::RefusedPort;
use rstest::rstest;
use secrecy::SecretString;

use super::live_reads::http::Store;
use super::providers::{
    client, globals, managed_key, mapped_call, provider_at, submission_timeout,
};
use super::{ProviderSpeechOperations, SpeechProviderConfigs, SpeechRequestCapture, object};
use crate::api::speech_call::call::SpeechCall;
use crate::api::speech_call::error::SpeechCallError;
use crate::api::speech_call::operations::SpeechOperations as _;
use crate::api::speech_call_plan::AspeechKeywords as _;
use crate::api::speech_providers::operations::SpeechClients;

const KEY: &str = "MINIMAX_API_KEY";
const BASE: &str = "MINIMAX_API_BASE";

#[test]
fn speech_keywords_expose_lookup_inputs_and_force_async() {
    let mut call = SpeechCall {
        model: String::from("tts-1"),
        input: String::from("hello"),
        voice: None,
        api_key: None,
        api_base: Some(String::from("https://example.test")),
        api_version: None,
        organization: None,
        project: None,
        custom_llm_provider: Some(String::from("minimax")),
        base_url: None,
        max_retries: None,
        timeout_seconds: None,
        metadata: None,
        response_format: None,
        speed: None,
        instructions: None,
        headers: None,
        client: None,
        shared_session: None,
        aspeech: false,
        kwargs: object("{}"),
    };
    assert_eq!(call.model(), Some("tts-1"));
    assert_eq!(call.api_base(), Some("https://example.test"));
    assert_eq!(call.custom_llm_provider(), Some("minimax"));
    call.force_async();
    assert!(call.aspeech);
}

#[rstest]
#[case::first(r#"{"voice_id":" NoVa ","id":"echo","name":"alloy"}"#, "female-yujie")]
#[case::second(r#"{"voice_id":" ","id":"echo","name":"alloy"}"#, "male-qn-jingying")]
#[case::last(r#"{"voice_id":"","id":"","name":" custom "}"#, "custom")]
#[case::default("{}", "male-qn-qingse")]
#[tokio::test]
async fn speech_dict_voices(#[case] fields: &str, #[case] expected: &str) {
    let configs = SpeechProviderConfigs::default();
    let mut call = mapped_call(
        &configs,
        Minimax,
        Some(SpeechVoice::Options(object(fields))),
        r#"{"speed":2.5,"response_format":"wav","instructions":"omit","extra_body":{"pitch":3}}"#,
    );
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        r#"{"status":0,"data":{"audio":"00ff41"}}"#,
    );
    let server = serve(answer, Duration::ZERO).unwrap();
    call.api_base = Some(format!("http://{}/custom///", server.address));
    call.api_key = Some(SecretString::from("given"));
    let reader = Arc::new(RecordingReader::default());
    let operations = ProviderSpeechOperations {
        transport: &client(),
        settings: &globals(),
        secrets: &live_with_reader(Arc::clone(&reader), None, Arc::default()),
        credentials: None,
    };
    let audio = operations.execute(call).await.unwrap();
    assert_eq!(audio.status, 200);
    assert_eq!(audio.body, b"\x00\xffA");
    assert_eq!(audio.headers["content-length"], "3");
    assert!(reader.reads.lock().unwrap().is_empty());
    assert_submission(&server.finish().unwrap(), expected);
}

fn assert_submission(sent: &Request, expected: &str) {
    assert_eq!(sent.line, "POST /custom/v1/t2a_v2 HTTP/1.1");
    assert!(sent.head.contains("authorization: Bearer given"));
    assert!(sent.head.contains("content-type: application/json"));
    assert!(sent.head.contains("x-request-id: speech-test"));
    assert_eq!(
        object(&sent.body),
        object(&format!(
            r#"{{
        "model":"speech-02-hd","text":"hello","stream":false,"output_format":"hex",
        "voice_setting":{{"voice_id":"{expected}","speed":2.0,"vol":1.0,"pitch":3}},
        "audio_setting":{{"sample_rate":32000,"bitrate":128000,"format":"wav","channel":1}}
    }}"#
        ))
    );
}

#[tokio::test]
async fn speech_live_key_rotation() {
    let answer = reply("200 OK", &[], r#"{"audio_file":"YWJj"}"#);
    let server = serve_each(vec![answer.clone(), answer]).unwrap();
    let reader = Arc::new(RecordingReader::default());
    reader.answers.lock().unwrap().extend([
        (KEY.to_owned(), String::from("first")),
        (BASE.to_owned(), format!("http://{}", server.address)),
    ]);
    let configs = SpeechProviderConfigs::default();
    let operations = ProviderSpeechOperations {
        transport: &client(),
        settings: &Settings::default(),
        secrets: &live_with_reader(Arc::clone(&reader), None, Arc::default()),
        credentials: None,
    };
    let call = || {
        mapped_call(
            &configs,
            Minimax,
            Some(SpeechVoice::Name(String::from("onyx"))),
            "{}",
        )
    };
    assert_eq!(operations.execute(call()).await.unwrap().body, b"abc");
    reader
        .answers
        .lock()
        .unwrap()
        .insert(KEY.to_owned(), String::from("second"));
    assert_eq!(operations.execute(call()).await.unwrap().body, b"abc");
    let requests = server.finish().unwrap();
    assert!(requests[0].head.contains("authorization: Bearer first"));
    assert!(requests[1].head.contains("authorization: Bearer second"));
    assert!(requests[1].body.contains("male-qn-badao"));
    assert_eq!(*reader.reads.lock().unwrap(), [KEY, BASE, KEY, BASE]);
}

#[rstest]
#[case::global("{}", "global")]
#[case::resolved(r#"{"api_key":"resolved"}"#, "resolved")]
#[tokio::test]
async fn speech_key_tiers(#[case] record: &str, #[case] key: &str) {
    let configs = SpeechProviderConfigs::default();
    let mut call = mapped_call(&configs, Minimax, None, "{}");
    call.litellm_params = object(record);
    let reader = Arc::new(RecordingReader::default());
    let capture = SpeechRequestCapture {
        request: Mutex::default(),
    };
    let operations = ProviderSpeechOperations {
        transport: &capture,
        settings: &globals(),
        secrets: &live_with_reader(Arc::clone(&reader), None, Arc::default()),
        credentials: None,
    };
    let error = operations.execute(call).await.unwrap_err();
    assert!(matches!(
        error,
        SpeechCallError::Provider { status: 500, .. }
    ));
    let sent = capture.request.lock().unwrap().take().unwrap();
    assert_eq!(sent.url.as_str(), "https://api.minimax.io/v1/t2a_v2");
    assert_eq!(sent.headers["authorization"], format!("Bearer {key}"));
    assert_eq!(*reader.reads.lock().unwrap(), [BASE]);
}

#[tokio::test]
async fn speech_missing_key() {
    let configs = SpeechProviderConfigs::default();
    let call = mapped_call(&configs, Minimax, None, "{}");
    let reader = Arc::new(RecordingReader::default());
    reader
        .answers
        .lock()
        .unwrap()
        .insert(KEY.to_owned(), String::new());
    let operations = ProviderSpeechOperations {
        transport: &client(),
        settings: &Settings::default(),
        secrets: &live_with_reader(Arc::clone(&reader), None, Arc::default()),
        credentials: None,
    };
    let error = operations.execute(call).await.unwrap_err();
    assert!(matches!(
        error,
        SpeechCallError::Sdk {
            class: "ValueError",
            ..
        }
    ));
    assert!(error.to_string().contains(KEY));
    assert_eq!(*reader.reads.lock().unwrap(), [KEY]);
}

#[rstest]
#[case::status(r#"{"status":2,"ced":"key rejected"}"#, 200, "key rejected")]
#[case::url(r#"{"data":{"audio_url":"https://invalid.test"}}"#, 500, "URL output")]
#[case::missing("{}", 500, "No audio")]
#[case::invalid(r#"{"audio_file":"X"}"#, 500, "decode")]
#[tokio::test]
async fn speech_reply_errors(#[case] body: &str, #[case] status: u16, #[case] detail: &str) {
    let server = serve(reply("200 OK", &[], body), Duration::ZERO).unwrap();
    let configs = SpeechProviderConfigs::default();
    let mut call = mapped_call(&configs, Minimax, None, "{}");
    call.api_key = Some(SecretString::from("given"));
    call.api_base = Some(format!("http://{}", server.address));
    let operations = ProviderSpeechOperations {
        transport: &client(),
        settings: &Settings::default(),
        secrets: &live_with_reader(Arc::default(), None, Arc::default()),
        credentials: None,
    };
    let error = operations.execute(call).await.unwrap_err();
    server.finish().unwrap();
    assert!(matches!(error, SpeechCallError::Provider { status: actual, .. } if actual == status));
    assert!(error.to_string().contains(detail));
}

#[rstest]
#[case::speed(r#"{"speed":"invalid"}"#, "speed")]
#[case::format(r#"{"response_format":7}"#, "response_format")]
#[tokio::test]
async fn speech_invalid_options(#[case] params: &str, #[case] field: &str) {
    let configs = SpeechProviderConfigs::default();
    let mut call = mapped_call(
        &configs,
        Minimax,
        Some(SpeechVoice::Name(String::from("alloy"))),
        params,
    );
    call.api_base = Some(String::from("https://voice.test"));
    let capture = SpeechRequestCapture {
        request: Mutex::default(),
    };
    let operations = ProviderSpeechOperations {
        transport: &capture,
        settings: &globals(),
        secrets: &live_with_reader(Arc::default(), None, Arc::default()),
        credentials: None,
    };
    let error = operations.execute(call).await.unwrap_err();
    assert!(matches!(
        error,
        SpeechCallError::Provider { status: 400, .. }
    ));
    assert!(error.to_string().contains(field));
    assert!(capture.request.lock().unwrap().is_none());
}

#[tokio::test]
async fn speech_record_base_and_status() {
    let server = serve(reply("429 Too Many Requests", &[], "quota"), Duration::ZERO).unwrap();
    let configs = SpeechProviderConfigs::default();
    let mut call = mapped_call(&configs, Minimax, None, "{}");
    call.litellm_params = object(&format!(
        r#"{{"api_base":"http://{}","api_key":"record"}}"#,
        server.address
    ));
    call.api_key = Some(SecretString::from(""));
    call.api_base = Some(String::new());
    let reader = Arc::new(RecordingReader::default());
    let operations = ProviderSpeechOperations {
        transport: &client(),
        settings: &Settings::default(),
        secrets: &live_with_reader(Arc::clone(&reader), None, Arc::default()),
        credentials: None,
    };
    let error = operations.execute(call).await.unwrap_err();
    assert!(matches!(
        error,
        SpeechCallError::Provider { status: 429, .. }
    ));
    assert_eq!(error.to_string(), "quota");
    assert!(
        server
            .finish()
            .unwrap()
            .head
            .contains("authorization: Bearer record")
    );
    assert!(reader.reads.lock().unwrap().is_empty());
}

#[rstest]
#[case::headers(false)]
#[case::body(true)]
#[tokio::test]
async fn speech_post_timeout(#[case] partial: bool) {
    submission_timeout(Minimax, partial, 1).await;
}

#[tokio::test]
async fn speech_retries_connect() {
    let refused = RefusedPort::bind().unwrap();
    let server = serve(
        reply("200 OK", &[], r#"{"audio_file":"YWJj"}"#),
        Duration::ZERO,
    )
    .unwrap();
    let configs = SpeechProviderConfigs::default();
    let mut call = mapped_call(&configs, Minimax, None, "{}");
    call.api_base = Some(String::from("http://speech.test"));
    let transport = SpeechClients {
        shared: &provider_at(refused.address),
        tasks: &client(),
        shared_poll: None,
        deployment: Some("voice"),
        httpx: false,
        runway_versions: &[],
        fresh: || ready(Some(provider_at(server.address))),
    };
    let operations = ProviderSpeechOperations {
        transport: &transport,
        settings: &globals(),
        secrets: &live_with_reader(Arc::default(), None, Arc::default()),
        credentials: None,
    };
    assert_eq!(operations.execute(call).await.unwrap().body, b"abc");
    let sent = server.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/t2a_v2 HTTP/1.1");
    assert!(sent.head.contains("authorization: Bearer global"));
    assert_eq!(object(&sent.body)["text"], "hello");
}

fn deployment_clients() -> ProxiedClient {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let config = loader.load("litellm_settings: {ssl_verify: false}\nmodel_list:\n  - model_name: voice\n    litellm_params: {model: minimax/speech-02-hd, ssl_verify: true}").unwrap();
    let environment = BTreeMap::new();
    let policy = client().policy;
    let tls = TlsPolicy::resolve(&config, &environment, None).unwrap();
    let mut shared = ProxiedClient::outbound_with_tls(&policy, &tls).unwrap();
    let selected = ProxiedClient::outbound_for_deployment(
        &shared.policy,
        &config,
        &config.model_list[0],
        &environment,
    )
    .unwrap();
    shared.deployments = Arc::new(BTreeMap::from([(String::from("voice"), selected)]));
    shared
}

#[tokio::test]
async fn speech_uses_deployment_tls() {
    let shared = deployment_clients();
    // Closing just the global client makes the selected TLS pool observable on loopback.
    shared.tracker.close();
    let transport = SpeechClients {
        shared: &shared,
        tasks: &client(),
        shared_poll: None,
        deployment: Some("voice"),
        httpx: false,
        runway_versions: &[],
        fresh: || -> Ready<Option<ProxiedClient>> {
            panic!("the deployment client must handle this submission")
        },
    };
    let server = serve(
        reply("200 OK", &[], r#"{"audio_file":"YWJj"}"#),
        Duration::ZERO,
    )
    .unwrap();
    let configs = SpeechProviderConfigs::default();
    let mut call = mapped_call(&configs, Minimax, None, "{}");
    call.api_base = Some(format!("http://{}", server.address));
    let operations = ProviderSpeechOperations {
        transport: &transport,
        settings: &globals(),
        secrets: &live_with_reader(Arc::default(), None, Arc::default()),
        credentials: None,
    };
    assert_eq!(operations.execute(call).await.unwrap().body, b"abc");
    assert_eq!(server.finish().unwrap().line, "POST /v1/t2a_v2 HTTP/1.1");
}

#[tokio::test]
async fn speech_uncached_vault() {
    managed_key(Minimax, Store::Vault, KEY).await;
}

#[tokio::test]
async fn speech_uncached_cyberark() {
    managed_key(Minimax, Store::CyberArk, KEY).await;
}
