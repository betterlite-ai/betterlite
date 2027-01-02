#![cfg(test)]

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::audio_file_input::ProcessedAudioFile;
use betterlite_sdk::call_wrapper::ports::WrapperClock;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use chrono::{DateTime, FixedOffset};
use futures_util::{StreamExt as _, stream};
use rust_decimal::Decimal;
use uuid::Uuid;

use super::{Answer, transcript_fields};
use crate::api::audio_routes::calls::{AudioCallType, ServedSpeech, ServedTranscription};
use crate::app::inference::attempt_logging::own_call::tests::{OwnEvent, OwnLog, record_own};
use crate::app::inference::router_calls::audio_executors::handoff::UploadHandoff;
use crate::app::inference::router_calls::audio_executors::{AudioExecutor, audio_executors, setup};
use crate::app::inference::router_calls::tests::installed;
use crate::app::inference::router_calls::{cache_executor, proxy_seam};
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::state::ServerState;

#[test]
fn audio_executors_preserve_hidden_duration() {
    let slots = UploadHandoff {
        identify: Uuid::nil,
        entries: Mutex::default(),
    };
    let clip = ProcessedAudioFile {
        file_content: b"RIFF-wav".to_vec(),
        filename: "clip.wav".to_owned(),
        content_type: "audio/wav".to_owned(),
    };
    let held = slots
        .register(Some(clip), &JsonObject::new(), None)
        .unwrap();
    let transcript = r#"{"text":"heard","_hidden_params":{"audio_transcription_duration":4,"response_cost":900}}"#;
    let served = ServedTranscription {
        response: serde_json::from_str(transcript).unwrap(),
        additional_headers: AdditionalHeaders::new(),
        model_id: "heard".to_owned(),
        api_base: String::new(),
        cache_key: None,
    };
    let mut hidden = JsonObject::new();
    let body = transcript_fields(&served, &held.media, &mut hidden).unwrap();
    let expected: JsonObject =
        serde_json::from_str(r#"{"audio_transcription_duration":4}"#).unwrap();
    assert_eq!(hidden, expected);
    assert!(!body.contains_key("_hidden_params"));
}

// every reading is a second after the one before, so two readings of the call's end never agree by chance
struct Stepping(AtomicI64);

impl WrapperClock for Stepping {
    fn now(&self) -> DateTime<FixedOffset> {
        let step = self.0.fetch_add(1_i64, Ordering::Relaxed);
        let seconds = 1_800_000_000_i64.checked_add(step).unwrap();
        DateTime::from_timestamp(seconds, 0_u32)
            .unwrap()
            .fixed_offset()
    }

    fn monotonic(&self) -> Duration {
        let step = self.0.fetch_add(1_i64, Ordering::Relaxed);
        Duration::from_secs(u64::try_from(step).unwrap())
    }
}

fn speech_reply(clock: Arc<Stepping>) -> Answer {
    let body = stream::once(async move {
        clock.0.fetch_add(100_i64, Ordering::Relaxed);
        Ok(b"ID3".to_vec())
    })
    .boxed();
    let served = ServedSpeech {
        body,
        content_type: Some("audio/mpeg".to_owned()),
        model_id: "only".to_owned(),
        api_base: "http://127.0.0.1:1/v1".to_owned(),
        response_cost: None,
    };
    Answer::Speech(Box::new(served), None, None, None)
}

fn speech_executor(clock: Arc<Stepping>) -> (Arc<ServerState>, Arc<AudioExecutor>, Arc<OwnLog>) {
    let state = installed(
        "model_list:
  - model_name: voice
    model_info: {id: only}
    litellm_params: {model: openai/tts-1, api_key: row-key}",
    );
    let logged = record_own(&state);
    let seam = proxy_seam(&state).unwrap();
    let (_, picker) = cache_executor(&state, &seam);
    let (mut audio, entries) = audio_executors(&state, &seam, picker).unwrap();
    drop(entries);
    Arc::get_mut(&mut audio).unwrap().clock = clock;
    (state, audio, logged)
}

// the hidden _response_ms of the logged binary summary, in seconds
fn response_window(event: &OwnEvent) -> Decimal {
    let Some(Json::Object(summary)) = &event.response else {
        panic!("the speech logged no summary: {:?}", event.response);
    };
    let Some(Json::Object(hidden)) = summary.get("_hidden_params") else {
        panic!("the summary has no hidden params: {summary:?}");
    };
    let Some(Json::Number(recorded)) = hidden.get("_response_ms") else {
        panic!("the hidden params have no _response_ms: {hidden:?}");
    };
    let millis = recorded.to_string().parse::<Decimal>().unwrap();
    millis.checked_div(Decimal::from(1000_u32)).unwrap()
}

// the body is read before the response metadata, so its delay is in the window, and _response_ms and the logged window close on one reading
#[tokio::test]
async fn audio_executors_speech_ends_on_one_reading_after_its_body() {
    let clock = Arc::new(Stepping(AtomicI64::default()));
    let (state, audio, logged) = speech_executor(Arc::clone(&clock));
    let mut request = GenericRequest {
        call_type: "aspeech".to_owned(),
        args: serde_json::from_str(
            r#"{"model_info":{"id":"only"},"model":"openai/tts-1","input":"hello","voice":"alloy"}"#,
        ).unwrap(),
        logging: None,
        caller: None,
    };
    let start = clock.now();
    let (_, exits, logging) =
        setup::open(&audio, &state, &mut request, AudioCallType::Speech, start)
            .await
            .unwrap();
    let own = exits.map(|call| (call, logging));
    let reply = speech_reply(clock);
    let answer = Box::pin(reply.finish(&audio, &request, start, own))
        .await
        .unwrap();
    let GenericOutcome::Bytes(bytes) = answer else {
        panic!("expected the speech bytes");
    };
    assert_eq!(bytes, b"ID3");
    drain_tasks(&state).await;
    let successes = logged.successes();
    let [event] = successes.as_slice() else {
        panic!("expected one success, got {}", successes.len());
    };
    let window = response_window(event);
    assert_eq!(window, Decimal::from(101_u32));
    assert_eq!(event.response_time, window);
}
