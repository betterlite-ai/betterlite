use std::collections::BTreeMap;

use betterlite_http_fixture::server::Serving;
use betterlite_openai::speech::request::SpeechOptions;
use futures_util::StreamExt as _;

use super::live_calls::{Live, production_calls, reader, transcribe, upstream};
use crate::api::audio_routes::calls::{AudioCalls as _, SpeechCallInput};
use crate::api::audio_routes::production::ProductionCalls;
use crate::state::ServerState;

const SPEECH_MODEL: &str = "elevenlabs/eleven_multilingual_v2";
const DEEPGRAM_REPLY: &str = r#"{"metadata":{"duration":1},"results":{"channels":[{"alternatives":[{"transcript":"hello","confidence":0.9}]}]}}"#;

async fn speak(calls: &ProductionCalls<ServerState>) -> Vec<u8> {
    let options = SpeechOptions::default();
    let input = SpeechCallInput {
        model: "model",
        input: "hello",
        voice: "Rachel",
        options: &options,
    };
    let served = calls.speech(input).await.unwrap();
    let chunks: Vec<_> = served.body.collect().await;
    chunks.into_iter().flat_map(Result::unwrap).collect()
}

// the upstream request's head, lowercased so a header name matches in any case
fn sent_head(serving: Serving) -> String {
    serving
        .finish()
        .expect("the upstream request")
        .head
        .to_lowercase()
}

#[tokio::test]
async fn provider_reads_a_hosted_elevenlabs_key_reaches_the_speech_upstream() {
    let (serving, base) = upstream("audio/mpeg", "audio-bytes");
    let recording = reader(&[("ELEVENLABS_API_KEY", "vault-key")]);
    let calls = production_calls(Live {
        model: SPEECH_MODEL,
        api_key: None,
        api_base: Some(&base),
        recording: &recording,
        hosted: &["ELEVENLABS_API_KEY"],
        map: BTreeMap::from([(String::from("ELEVENLABS_API_KEY"), String::from("map-key"))]),
    });
    assert_eq!(speak(&calls).await, b"audio-bytes");
    let head = sent_head(serving);
    assert!(head.contains("xi-api-key: vault-key"), "{head}");
}

#[tokio::test]
async fn provider_reads_a_changed_answer_reaches_the_next_request() {
    let (first, first_base) = upstream("audio/mpeg", "first-audio");
    let recording = reader(&[("ELEVENLABS_API_KEY", "first-key")]);
    let live_map = BTreeMap::from([(String::from("ELEVENLABS_API_BASE"), first_base)]);
    let calls = production_calls(Live {
        model: SPEECH_MODEL,
        api_key: None,
        api_base: None,
        recording: &recording,
        hosted: &["ELEVENLABS_API_KEY"],
        map: live_map,
    });
    assert_eq!(speak(&calls).await, b"first-audio");
    assert!(sent_head(first).contains("xi-api-key: first-key"));
    let (second, second_base) = upstream("audio/mpeg", "second-audio");
    recording.answers.lock().unwrap().insert(
        String::from("ELEVENLABS_API_KEY"),
        String::from("second-key"),
    );
    let shared = &calls.executor.shared;
    shared
        .live_secrets
        .environment
        .lock()
        .await
        .insert(String::from("ELEVENLABS_API_BASE"), second_base);
    assert_eq!(speak(&calls).await, b"second-audio");
    assert!(sent_head(second).contains("xi-api-key: second-key"));
}

#[tokio::test]
async fn provider_reads_a_hosted_deepgram_key_is_sent_as_a_token() {
    let (serving, base) = upstream("application/json", DEEPGRAM_REPLY);
    let recording = reader(&[("DEEPGRAM_API_KEY", "vault-deepgram-key")]);
    let calls = production_calls(Live {
        model: "deepgram/nova-2",
        api_key: None,
        api_base: Some(&base),
        recording: &recording,
        hosted: &["DEEPGRAM_API_KEY"],
        map: BTreeMap::new(),
    });
    let served = transcribe(&calls).await.unwrap();
    assert_eq!(served.response.text.as_deref(), Some("hello"));
    let head = sent_head(serving);
    assert!(
        head.contains("authorization: token vault-deepgram-key"),
        "{head}"
    );
}

#[tokio::test]
async fn provider_reads_a_hosted_soniox_key_reaches_the_upload() {
    let (serving, base) = upstream("application/json", r#"{"id":"file-id"}"#);
    let recording = reader(&[("SONIOX_API_KEY", "vault-soniox-key")]);
    let calls = production_calls(Live {
        model: "soniox/soniox",
        api_key: None,
        api_base: Some(&base),
        recording: &recording,
        hosted: &["SONIOX_API_KEY"],
        map: BTreeMap::new(),
    });
    // the fixture answers only the upload, so the pipeline fails on the next step
    let Err(_) = transcribe(&calls).await else {
        panic!("the closed fixture stops the pipeline after the upload");
    };
    let head = sent_head(serving);
    assert!(
        head.contains("authorization: bearer vault-soniox-key"),
        "{head}"
    );
}
