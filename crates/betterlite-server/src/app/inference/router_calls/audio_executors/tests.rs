#![cfg(test)]

use secrecy::SecretString;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_wrapper::ports::WrapperClock;
use betterlite_sdk::router_call_contract::{
    GenericCallExecutor as _, GenericOutcome, GenericRequest,
};
use betterlite_vertex::token_cache::key::CredentialKey;
use betterlite_vertex::token_cache::record::{CacheRecord, CredentialSnapshot};
use betterlite_vertex::token_cache::state::TokenState;
use chrono::{DateTime, FixedOffset};
use rust_decimal::Decimal;

use super::{EMBED_CONFIG, installed, json_request, proxy_seam};
use crate::app::inference::attempt_logging::own_call::tests::{OwnEvent, OwnLog, record_own};
use crate::app::inference::router_calls::audio_executors::handoff::UploadHandoff;
use crate::app::inference::router_calls::audio_executors::{AudioExecutor, audio_executors};
use crate::app::inference::router_calls::cache_executor;
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::state::ServerState;

#[tokio::test]
async fn audio_executors_use_startup_id() {
    let upstream = serve(
        reply("200 OK", &[("content-type", "audio/mpeg")], "ID3"),
        Duration::ZERO,
    )
    .unwrap();
    let state = installed(&format!(
        "model_list:
  - model_name: voice
    model_info: {{id: first}}
    litellm_params: {{model: openai/tts-1, api_key: unused, api_base: http://127.0.0.1:1}}
  - model_name: voice
    model_info: {{id: second}}
    litellm_params: {{model: openai/tts-1, api_key: second-key, api_base: 'http://{}/v1'}}",
        upstream.address
    ));
    let seam = proxy_seam(&state).unwrap();
    let (_, picker) = cache_executor(&state, &seam);
    let (_audio, entries) = audio_executors(&state, &seam, picker).unwrap();
    let [(speech, executor), (transcription, _)] = entries.as_slice() else {
        panic!("expected both audio executors");
    };
    assert_eq!(speech, "aspeech");
    assert_eq!(transcription, "atranscription");
    let request = GenericRequest {
        call_type: speech.clone(),
        args: json_request(
            r#"{"model_info":{"id":"second"},"model":"openai/tts-1","input":"hello","voice":"alloy"}"#,
        ),
        logging: None,
        caller: None,
    };
    let answer = executor.call(request).await.unwrap();
    let GenericOutcome::Bytes(bytes) = answer else {
        panic!("expected the speech bytes");
    };
    assert_eq!(bytes, b"ID3");
    let sent = upstream.finish().unwrap();
    assert!(sent.head.to_lowercase().contains("bearer second-key"));
    assert!(sent.body.contains("alloy"));
    assert!(sent.body.contains("hello"));
}

// a row outside the startup list drops the chain's OpenAI default, so the transport sends to the live OPENAI_BASE_URL
#[tokio::test]
async fn audio_executors_unindexed_row_sends_to_the_live_base() {
    let upstream = serve(
        reply("200 OK", &[("content-type", "audio/mpeg")], "ID3"),
        Duration::ZERO,
    )
    .unwrap();
    let state = installed(
        "model_list:
  - model_name: voice
    model_info: {id: only}
    litellm_params: {model: openai/tts-1, api_key: row-key}",
    );
    let base = format!("http://{}/v1", upstream.address);
    let live = &state.shared.live_secrets.environment;
    live.lock().await.insert("OPENAI_BASE_URL".to_owned(), base);
    let seam = proxy_seam(&state).unwrap();
    let (_, picker) = cache_executor(&state, &seam);
    let (audio, _entries) = audio_executors(&state, &seam, picker).unwrap();
    let request = GenericRequest {
        call_type: "aspeech".to_owned(),
        args: json_request(
            r#"{"model_info":{"id":"only"},"model":"openai/tts-1","input":"hello","voice":"alloy","api_key":"row-key","_betterlite_startup_index":null}"#,
        ),
        logging: None,
        caller: None,
    };
    let GenericOutcome::Bytes(bytes) = audio.call(request).await.unwrap() else {
        panic!("expected the speech bytes");
    };
    assert_eq!(bytes, b"ID3");
    let mut finishing = JoinSet::new();
    finishing.spawn_blocking(move || upstream.finish());
    let sent = finishing.join_next().await.unwrap().unwrap().unwrap();
    assert!(sent.line.starts_with("POST /v1/audio/speech "));
    assert!(sent.head.to_lowercase().contains("bearer row-key"));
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

// a speech upstream that reads the request head, sends its own, moves the clock a hundred seconds on, then sends the body
async fn delayed_speech(listener: TcpListener, clock: Arc<Stepping>) {
    let (mut stream, _peer) = listener.accept().await.unwrap();
    let mut head = Vec::new();
    let mut chunk = [0_u8; 1024];
    while !head.windows(4).any(|window| window == b"\r\n\r\n") {
        let read = stream.read(&mut chunk).await.unwrap();
        assert!(read > 0, "the client closed before its request head");
        head.extend_from_slice(chunk.get(..read).unwrap());
    }
    let answer = b"HTTP/1.1 200 OK\r\ncontent-type: audio/mpeg\r\ncontent-length: 3\r\n\r\n";
    stream.write_all(answer).await.unwrap();
    sleep(Duration::from_millis(200)).await;
    clock.0.fetch_add(100_i64, Ordering::Relaxed);
    stream.write_all(b"ID3").await.unwrap();
}

// the audio executor over one speech deployment at the address, reading the given clock, with its own log recorded
fn speech_executor(
    address: SocketAddr,
    clock: Arc<Stepping>,
) -> (Arc<ServerState>, Arc<AudioExecutor>, Arc<OwnLog>) {
    let state = installed(&format!(
        "model_list:
  - model_name: voice
    model_info: {{id: only}}
    litellm_params: {{model: openai/tts-1, api_key: row-key, api_base: 'http://{address}/v1'}}"
    ));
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
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let clock = Arc::new(Stepping(AtomicI64::new(0_i64)));
    let mut serving = JoinSet::new();
    let upstream = delayed_speech(listener, Arc::clone(&clock));
    serving.spawn(timeout(Duration::from_secs(10), upstream));
    let (state, audio, logged) = speech_executor(address, clock);
    let request = GenericRequest {
        call_type: "aspeech".to_owned(),
        args: json_request(
            r#"{"model_info":{"id":"only"},"model":"openai/tts-1","input":"hello","voice":"alloy"}"#,
        ),
        logging: None,
        caller: None,
    };
    let GenericOutcome::Bytes(bytes) = audio.call(request).await.unwrap() else {
        panic!("expected the speech bytes");
    };
    assert_eq!(bytes, b"ID3");
    let served = timeout(Duration::from_secs(10), serving.join_next()).await;
    served.unwrap().unwrap().unwrap().unwrap();
    drain_tasks(&state).await;
    let successes = logged.successes();
    let [event] = successes.as_slice() else {
        panic!("expected one success, got {}", successes.len());
    };
    let window = response_window(event);
    assert!(window > Decimal::from(100_u32), "{window}");
    assert_eq!(event.response_time, window);
}

#[tokio::test]
async fn audio_executors_missing_upload() {
    let state = installed(EMBED_CONFIG);
    let seam = proxy_seam(&state).unwrap();
    let (_, picker) = cache_executor(&state, &seam);
    let (audio, _entries) = audio_executors(&state, &seam, picker).unwrap();
    let result = audio
        .call(GenericRequest {
            call_type: "atranscription".to_owned(),
            args: json_request(r#"{"model":"openai/whisper-1","file":"missing"}"#),
            logging: None,
            caller: None,
        })
        .await;
    let Err(failure) = result else {
        panic!("no upload registered");
    };
    assert!(failure.to_string().contains("upload"));
    assert_eq!(failure.class().metadata().status_code, 500);
}

#[test]
fn audio_executors_release_slot() {
    let slots = UploadHandoff {
        identify: Uuid::nil,
        entries: Mutex::default(),
    };
    let fields = json_request(r#"{"voice":{"voice_id":"named"}}"#);
    let held = slots
        .register(None, &fields, Some(SecretString::from("caller")))
        .unwrap();
    assert_eq!(held.id, Uuid::nil().to_string());
    assert!(slots.register(None, &fields, None).is_err());
    let active = slots.get(&held.id).unwrap();
    assert!(Arc::ptr_eq(&active, &held.media));
    drop(held);
    assert!(slots.is_empty());
    let next = slots.register(None, &fields, None).unwrap();
    assert!(!Arc::ptr_eq(&active, &next.media));
}

impl UploadHandoff {
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.lock().unwrap().is_empty()
    }
}

impl AudioExecutor {
    pub(crate) fn seed_vertex(&self) {
        let key = CredentialKey {
            credential: Some(SecretString::from("audio-account")),
            project: Some("audio-project".to_owned()),
        };
        let credential = Arc::new(CredentialSnapshot {
            token: Some(SecretString::from("audio-token")),
            state: Some(TokenState::Fresh),
            expires_at: None,
            expired: Some(false),
            valid: Some(true),
            quota_project_id: None,
            project_id: None,
        });
        self.mint
            .store_record(key, CacheRecord::Legacy { credential });
    }
}
