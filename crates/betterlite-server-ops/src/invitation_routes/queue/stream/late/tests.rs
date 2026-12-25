#![cfg(test)]

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::QueueLateFailure;
use crate::invitation_routes::state::QueueFailureHook;
use betterlite_server_base::auth_context::testing::master_caller;
use betterlite_server_base::first_byte_sse::LateFailureHook as _;
use betterlite_server_base::sse_error_frames::SseFailure;

struct RecordingHook {
    calls: Mutex<usize>,
}

impl RecordingHook {
    fn calls(&self) -> usize {
        *self.calls.lock().expect("the hook lock")
    }
}

#[async_trait]
impl QueueFailureHook for RecordingHook {
    async fn post_call_failure(
        &self,
        _caller: &Principal,
        _exception: &ProxyException,
        _request_data: &JsonMap,
    ) -> Option<ProxyException> {
        let mut calls = self.calls.lock().expect("the hook lock");
        *calls = calls.saturating_add(1);
        None
    }
}

fn principal() -> Principal {
    master_caller().principal
}

fn failure() -> SseFailure {
    SseFailure {
        status_code: Some(500),
        code: None,
        error_type: None,
        param: None,
        detail: Some(Box::new(JsonValue::String("boom".to_owned()))),
        provider_specific_fields: None,
    }
}

#[tokio::test]
async fn a_late_failure_runs_the_hook_and_keeps_its_none() {
    let hook = Arc::new(RecordingHook {
        calls: Mutex::new(0),
    });
    let recording: Arc<RecordingHook> = Arc::clone(&hook);
    let failure_hook: Arc<dyn QueueFailureHook> = recording;
    let late = QueueLateFailure {
        hook: failure_hook,
        caller: principal(),
        data: JsonMap::new(),
    };
    let Ok(answered) = late.late_failure(&failure()).await else {
        panic!("the test hook answers without raising");
    };
    assert!(answered.is_none());
    assert_eq!(hook.calls(), 1);
}
