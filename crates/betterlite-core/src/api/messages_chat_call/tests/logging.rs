use std::sync::Mutex;
use std::time::Duration;

use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_models::decisions::Json;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use indexmap::IndexMap;
use serde_json::from_str;

use crate::api::messages_chat_call::records::{ANTHROPIC_MESSAGES_CALL_TYPE, LOGGING_OBJECT};
use crate::api::messages_chat_transform::settings::AdapterSettings;

use super::{
    Completion, Declared, NoBridge, Quiet, RecordingDispatch, base_deps, include_usage, json_value,
    messages_call, policies, run_sync, translated,
};

pub(super) fn logging_state() -> LoggingState {
    let init: LoggingInit = from_str(
        r#"{"model":"gpt-4o-mini","call_type":"completion","start_time":"2026-01-01T00:00:00+00:00","litellm_call_id":"call-1","function_id":"fn-1"}"#,
    )
    .expect("the logging init parses");
    let mut context = CorrelationContext::default();
    LoggingState::new(
        init,
        CorrelationSetup {
            context: &mut context,
            settings: CorrelationSettings::default(),
        },
        &Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("the default redactor builds"),
        || String::from("generated-trace"),
        Duration::default,
    )
    .expect("the logging fixture builds")
}

#[tokio::test]
async fn logging_object_update() {
    let messages = vec![json_value(r#"{"role":"user","content":"Hi"}"#)];
    let mut extras = IndexMap::new();
    extras.insert(LOGGING_OBJECT.to_owned(), Json::Object(IndexMap::new()));
    let state = Mutex::new(logging_state());
    let completion = Completion::failing();
    let dispatcher = RecordingDispatch::new(None);
    let quiet = Quiet::new();
    let bridge = NoBridge;
    let declared = Declared;
    let settings = AdapterSettings::new(&declared);
    let deps = base_deps(
        policies(settings, &quiet, &bridge),
        &dispatcher,
        None,
        &completion,
    );
    let mut message_call = messages_call(&messages, extras, None);
    message_call.arguments.stream = Some(true);
    message_call.logging = Some(&state);
    run_sync(&mut message_call, &deps, &translated())
        .await
        .err()
        .expect("the failing stream stops the call");
    let updated = state.lock().unwrap();
    assert_eq!(updated.call_type, ANTHROPIC_MESSAGES_CALL_TYPE);
    assert_eq!(updated.stream_options, Some(include_usage()));
}
