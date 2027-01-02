#![cfg(test)]

use secrecy::SecretString;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;

use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_sdk::router_call_contract::{
    GenericCallExecutor as _, GenericOutcome, GenericRequest,
};
use betterlite_vertex::token_cache::key::CredentialKey;
use betterlite_vertex::token_cache::record::{CacheRecord, CredentialSnapshot};
use betterlite_vertex::token_cache::state::TokenState;

use super::{EMBED_CONFIG, installed, json_request, proxy_seam};
use crate::app::inference::evals::tests::capture;
use crate::app::inference::router_calls::audio_executors::handoff::UploadHandoff;
use crate::app::inference::router_calls::audio_executors::{AudioExecutor, audio_executors};
use crate::app::inference::router_calls::cache_executor;
use crate::state::ServerState;

#[tokio::test]
async fn audio_executors_use_startup_id() {
    let upstream = serve(
        reply("200 OK", &[("content-type", "audio/mpeg")], "ID3"),
        Duration::ZERO,
    )
    .unwrap();
    let state = two_deployments(upstream.address);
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
    let sent = capture(upstream).await.unwrap();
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
    let sent = capture(upstream).await.unwrap();
    assert!(sent.line.starts_with("POST /v1/audio/speech "));
    assert!(sent.head.to_lowercase().contains("bearer row-key"));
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

fn two_deployments(address: SocketAddr) -> Arc<ServerState> {
    installed(&format!(
        "model_list:
  - model_name: voice
    model_info: {{id: first}}
    litellm_params: {{model: openai/tts-1, api_key: unused, api_base: http://127.0.0.1:1}}
  - model_name: voice
    model_info: {{id: second}}
    litellm_params: {{model: openai/tts-1, api_key: second-key, api_base: 'http://{address}/v1'}}"
    ))
}
