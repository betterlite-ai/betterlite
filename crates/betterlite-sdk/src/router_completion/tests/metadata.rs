use std::mem::take;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use chrono::{DateTime, FixedOffset, TimeDelta};
use rstest::rstest;

use super::answer_hidden;
use super::support::{Harness, chat_stream, deployment, json, lock, settings, text};
use crate::call_setup::correlation::CallOutcome;
use crate::call_wrapper::metadata::{MetadataUpdate, ResponseMetadataUpdater};
use crate::call_wrapper::tests::support::StepClock;

// one update the port saw: the map as it was handed over, the call it came from and whether a logging handle came along
struct SeenUpdate {
    hidden: Option<JsonObject>,
    call_type: String,
    model: Option<String>,
    start: DateTime<FixedOffset>,
    end: DateTime<FixedOffset>,
    logged: bool,
}

// update_response_metadata's stand-in: it marks every map it is handed, so the answer shows where the port wrote
#[derive(Default)]
struct RecordingMetadata {
    updates: Mutex<Vec<SeenUpdate>>,
}

#[async_trait]
impl ResponseMetadataUpdater for RecordingMetadata {
    async fn update(&self, hidden: Option<&mut JsonObject>, update: MetadataUpdate<'_>) {
        let seen = SeenUpdate {
            hidden: hidden.as_deref().cloned(),
            call_type: update.call_type.to_owned(),
            model: update.model.map(str::to_owned),
            start: update.times.start,
            end: update.times.end,
            logged: update.logging.is_some(),
        };
        if let Some(map) = hidden {
            map.insert(String::from("stamped"), Json::Bool(true));
        }
        lock(&self.updates).push(seen);
    }
}

#[rstest]
#[case::response(CallOutcome::Response(json(
    r#"{"id":"answer","_hidden_params":{"kept":true}}"#
)))]
#[case::responses_stream(CallOutcome::ResponsesStream(json(r#"{"id":"resp"}"#)))]
#[case::stream_seed(chat_stream(Vec::new()))]
#[tokio::test]
async fn every_answer_shape_reaches_the_port_after_the_identity(
    #[case] outcome: CallOutcome,
    #[values(false, true)] blocking: bool,
) {
    let mut harness = Harness::new(settings(), deployment("group", "openai/gpt-4o"));
    let port = Arc::new(RecordingMetadata::default());
    let recorder = Arc::clone(&port);
    let parts = Arc::get_mut(&mut harness.router.parts).unwrap();
    parts.metadata = recorder;
    parts.clock = Arc::new(StepClock::default());
    let hidden = answer_hidden(&harness, outcome, blocking).await;
    assert_eq!(hidden.get("stamped"), Some(&Json::Bool(true)));
    assert_eq!(hidden.get("model_id"), Some(&text("dep-1")));
    let base = text("https://dep.example");
    assert_eq!(hidden.get("api_base"), Some(&base));
    let updates = take(&mut *lock(&port.updates));
    let [seen] = updates.as_slice() else {
        panic!("the port runs once per answer");
    };
    let handed = seen.hidden.as_ref().expect("the port is handed a map");
    assert_eq!(handed.get("model_id"), Some(&text("dep-1")));
    assert_eq!(handed.get("api_base"), Some(&base));
    let call_type = if blocking {
        "completion"
    } else {
        "acompletion"
    };
    assert_eq!(seen.call_type, call_type);
    assert_eq!(seen.model.as_deref(), Some("openai/gpt-4o"));
    assert_eq!(
        seen.end.signed_duration_since(seen.start),
        TimeDelta::seconds(1)
    );
    assert!(!seen.logged);
}
