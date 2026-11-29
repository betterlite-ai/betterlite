#[path = "messages_chat_call/fixtures/execution.rs"]
mod execution;
#[path = "messages_chat_call/fixtures/execution/frames.rs"]
mod frames;
#[path = "messages_chat_call/fixtures/execution/port.rs"]
mod port;
#[path = "messages_chat_call/fixtures/execution/refusal.rs"]
mod refusal;
#[path = "messages_chat_call/fixtures/support.rs"]
mod support;

use std::collections::BTreeMap;
use std::future::Future;

use betterlite_models::decisions::Json;
use serde::{Deserialize, Serialize};

use super::call_kind::CallKind;
use super::error::SdkHttpError;
use super::result::Failure;
use super::result::kinds::SdkResult;

// One sdk_http case runs anthropic_messages_handler once per run against the case's loopback provider
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Call {
    runs: Vec<execution::Run>,
}

// Every run's answer: the translated message, the drained stream or the failure, beside the traffic it caused
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Outcome {
    runs: Vec<RunOutcome>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RunOutcome {
    is_async: bool,
    response: Option<Json>,
    stream: Option<StreamOutcome>,
    failure: Option<Failure>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StreamOutcome {
    frames: Vec<String>,
    events: Vec<Json>,
}

impl CallKind for Call {
    fn send(
        &self,
        api_base: &str,
        _env: &BTreeMap<String, String>,
    ) -> impl Future<Output = Result<SdkResult, SdkHttpError>> {
        execution::execute(self, api_base)
    }
}
