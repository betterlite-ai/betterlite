use std::sync::atomic::Ordering;

use betterlite_models::decisions::Json;

use super::support::{
    Harness, deployment, deployment_with, executor_failure, lock, message, object, request,
    settings, text,
};
use crate::router_call_contract::error::GenericError;
use crate::router_completion::types::{AttemptScope, CallCounts, RouterError};
use crate::router_single_calls::AsyncCall;

#[tokio::test]
async fn audio_transcription_selection_gets_the_fake_prompt_message() {
    let harness = Harness::new(
        settings(),
        deployment("whisper", "whisper-1"),
        &["atranscription"],
    );
    let file = Json::Object(object(&[("name", text("audio.mp3"))]));
    harness
        .calls
        .async_call(
            "whisper",
            AsyncCall::Transcription(file.clone()),
            request(&[]),
            &AttemptScope::default(),
        )
        .await
        .expect("the transcription answers");
    let selections = lock(&harness.routing.selections);
    assert_eq!(selections.len(), 1);
    assert_eq!(selections[0].messages, Json::List(vec![message("prompt")]));
    assert!(!selections[0].sync);
    drop(selections);
    assert_eq!(
        *lock(&harness.fallbacks.updated),
        vec![String::from("whisper")]
    );
    let runs = lock(&harness.fallbacks.runs);
    assert_eq!(
        runs[0].request.get("original_function"),
        Some(&text("_atranscription"))
    );
    drop(runs);
    let executor = harness.executor("atranscription");
    let calls = lock(&executor.calls);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].call_type, "atranscription");
    let keys: Vec<&str> = calls[0].args.keys().map(String::as_str).collect();
    assert_eq!(keys, ["model", "api_base", "file", "caching", "client"]);
    assert_eq!(calls[0].args.get("file"), Some(&file));
    assert_eq!(calls[0].args.get("caching"), Some(&Json::Bool(false)));
    let client = Json::Object(object(&[("name", text("async-client"))]));
    assert_eq!(calls[0].args.get("client"), Some(&client));
}

#[tokio::test]
async fn audio_transcription_counts_the_group() {
    let harness = Harness::new(
        settings(),
        deployment("whisper", "whisper-1"),
        &["atranscription"],
    );
    harness
        .calls
        .async_call(
            "whisper",
            AsyncCall::Transcription(text("audio.mp3")),
            request(&[]),
            &AttemptScope::default(),
        )
        .await
        .expect("the transcription answers");
    assert_eq!(
        harness.counts("whisper"),
        CallCounts {
            total: 1,
            success: 1,
            fail: 0,
        }
    );
    assert_eq!(harness.counts("whisper-1"), CallCounts::default());
}

#[tokio::test]
async fn audio_transcription_failure_counts_the_group() {
    let harness = Harness::new(
        settings(),
        deployment("whisper", "whisper-1"),
        &["atranscription"],
    );
    harness
        .executor("atranscription")
        .fail_with(executor_failure());
    let result = harness
        .calls
        .async_call(
            "whisper",
            AsyncCall::Transcription(text("audio.mp3")),
            request(&[]),
            &AttemptScope::default(),
        )
        .await;
    assert!(matches!(result, Err(GenericError::Failed(_))));
    assert_eq!(
        harness.counts("whisper"),
        CallCounts {
            total: 1,
            success: 0,
            fail: 1,
        }
    );
    assert_eq!(harness.counts("whisper-1"), CallCounts::default());
}

#[tokio::test]
async fn audio_transcription_selection_failure_counts_the_group() {
    let harness = Harness::new(
        settings(),
        deployment("whisper", "whisper-1"),
        &["atranscription"],
    );
    *lock(&harness.routing.selection_error) = Some(RouterError::from("no deployment"));
    let result = harness
        .calls
        .async_call(
            "whisper",
            AsyncCall::Transcription(text("audio.mp3")),
            request(&[]),
            &AttemptScope::default(),
        )
        .await;
    assert!(matches!(result, Err(GenericError::Failed(_))));
    assert_eq!(
        harness.counts("whisper"),
        CallCounts {
            total: 0,
            success: 0,
            fail: 1,
        }
    );
}

#[tokio::test]
async fn audio_speech_binds_the_request_voice() {
    let harness = Harness::new(settings(), deployment("speech", "tts-1"), &["aspeech"]);
    harness
        .calls
        .async_call(
            "speech",
            AsyncCall::Speech {
                input: "hello",
                voice: Some("alloy"),
            },
            request(&[]),
            &AttemptScope::default(),
        )
        .await
        .expect("the speech call answers");
    let selections = lock(&harness.routing.selections);
    assert_eq!(selections[0].messages, Json::List(vec![message("prompt")]));
    assert!(!selections[0].sync);
    drop(selections);
    assert_eq!(
        *lock(&harness.fallbacks.updated),
        vec![String::from("speech")]
    );
    let runs = lock(&harness.fallbacks.runs);
    assert_eq!(
        runs[0].request.get("original_function"),
        Some(&text("_aspeech"))
    );
    drop(runs);
    let executor = harness.executor("aspeech");
    let calls = lock(&executor.calls);
    assert_eq!(calls[0].call_type, "aspeech");
    let keys: Vec<&str> = calls[0].args.keys().map(String::as_str).collect();
    assert_eq!(keys, ["model", "api_base", "input", "voice", "client"]);
    assert_eq!(calls[0].args.get("input"), Some(&text("hello")));
    assert_eq!(calls[0].args.get("voice"), Some(&text("alloy")));
    assert!(!calls[0].args.contains_key("caching"));
    let client = Json::Object(object(&[("name", text("async-client"))]));
    assert_eq!(calls[0].args.get("client"), Some(&client));
}

#[tokio::test]
async fn audio_speech_falls_back_to_the_deployment_voice() {
    let picked = deployment_with(
        "speech",
        &[("model", text("tts-1")), ("voice", text("nova"))],
    );
    let harness = Harness::new(settings(), picked, &["aspeech"]);
    harness
        .calls
        .async_call(
            "speech",
            AsyncCall::Speech {
                input: "hello",
                voice: None,
            },
            request(&[]),
            &AttemptScope::default(),
        )
        .await
        .expect("the speech call answers");
    let executor = harness.executor("aspeech");
    let calls = lock(&executor.calls);
    let keys: Vec<&str> = calls[0].args.keys().map(String::as_str).collect();
    assert_eq!(keys, ["model", "voice", "input", "client", "api_base"]);
    assert_eq!(calls[0].args.get("voice"), Some(&text("nova")));
}

#[tokio::test]
async fn audio_speech_sends_a_null_voice_when_neither_gave_one() {
    let harness = Harness::new(settings(), deployment("speech", "tts-1"), &["aspeech"]);
    harness
        .calls
        .async_call(
            "speech",
            AsyncCall::Speech {
                input: "hello",
                voice: None,
            },
            request(&[]),
            &AttemptScope::default(),
        )
        .await
        .expect("the speech call answers");
    let executor = harness.executor("aspeech");
    let calls = lock(&executor.calls);
    assert_eq!(calls[0].args.get("voice"), Some(&Json::Null));
}

#[tokio::test]
async fn audio_speech_counts_the_group() {
    let harness = Harness::new(settings(), deployment("speech", "tts-1"), &["aspeech"]);
    harness
        .calls
        .async_call(
            "speech",
            AsyncCall::Speech {
                input: "hello",
                voice: Some("alloy"),
            },
            request(&[]),
            &AttemptScope::default(),
        )
        .await
        .expect("the speech call answers");
    assert_eq!(
        harness.counts("speech"),
        CallCounts {
            total: 1,
            success: 1,
            fail: 0,
        }
    );
    assert_eq!(harness.counts("tts-1"), CallCounts::default());
}

#[tokio::test]
async fn audio_speech_selection_failure_counts_the_group() {
    let harness = Harness::new(settings(), deployment("speech", "tts-1"), &["aspeech"]);
    *lock(&harness.routing.selection_error) = Some(RouterError::from("no deployment"));
    let result = harness
        .calls
        .async_call(
            "speech",
            AsyncCall::Speech {
                input: "hello",
                voice: Some("alloy"),
            },
            request(&[]),
            &AttemptScope::default(),
        )
        .await;
    assert!(matches!(result, Err(GenericError::Failed(_))));
    assert_eq!(
        harness.counts("speech"),
        CallCounts {
            total: 0,
            success: 0,
            fail: 1,
        }
    );
}

#[tokio::test]
async fn audio_speech_holds_the_deployment_slot() {
    let harness = Harness::new(settings(), deployment("speech", "tts-1"), &["aspeech"]);
    harness.clients.give_slot.store(true, Ordering::SeqCst);
    harness
        .calls
        .async_call(
            "speech",
            AsyncCall::Speech {
                input: "hello",
                voice: Some("alloy"),
            },
            request(&[]),
            &AttemptScope::default(),
        )
        .await
        .expect("the speech call answers");
    assert_eq!(*lock(&harness.clients.slots), vec![String::from("speech")]);
    assert!(harness.clients.released.load(Ordering::SeqCst));
}

#[tokio::test]
async fn audio_transcription_does_not_read_the_deployment_model() {
    let picked = deployment_with("whisper", &[("api_base", text("https://dep.example"))]);
    let harness = Harness::new(settings(), picked, &["atranscription"]);
    let file = Json::Object(object(&[("name", text("audio.mp3"))]));
    harness
        .calls
        .async_call(
            "whisper",
            AsyncCall::Transcription(file),
            request(&[]),
            &AttemptScope::default(),
        )
        .await
        .expect("the transcription answers");
    assert_eq!(
        harness.counts("whisper"),
        CallCounts {
            total: 1,
            success: 1,
            fail: 0,
        }
    );
    let executor = harness.executor("atranscription");
    let calls = lock(&executor.calls);
    assert!(!calls[0].args.contains_key("model"));
    drop(calls);
}

#[tokio::test]
async fn audio_speech_does_not_read_the_deployment_model() {
    let picked = deployment_with("speech", &[("api_base", text("https://dep.example"))]);
    let harness = Harness::new(settings(), picked, &["aspeech"]);
    harness
        .calls
        .async_call(
            "speech",
            AsyncCall::Speech {
                input: "hello",
                voice: Some("alloy"),
            },
            request(&[]),
            &AttemptScope::default(),
        )
        .await
        .expect("the speech call answers");
    assert_eq!(
        harness.counts("speech"),
        CallCounts {
            total: 1,
            success: 1,
            fail: 0,
        }
    );
    let executor = harness.executor("aspeech");
    let calls = lock(&executor.calls);
    assert!(!calls[0].args.contains_key("model"));
    drop(calls);
}
