use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use aws_smithy_eventstream::frame::write_message_to;
use aws_smithy_types::event_stream::{Header, HeaderValue as FrameValue, Message};
use aws_smithy_types::str_bytes::StrBytes;
use axum::body::{Bytes, to_bytes};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_guardrails::guardrails::bedrock_passthrough::event_stream::hook::PostCallSuccessHook;
use betterlite_server_guardrails::guardrails::callback_caps::errors::{
    GuardrailGateError, ProxyHookError,
};
use betterlite_server_guardrails::guardrails::callback_caps::traits::{
    GuardrailCallback, GuardrailEvent, HookOverrides, ProxyCallback,
};
use betterlite_server_guardrails::guardrails::pipeline_slots::model_guardrails::{
    Deployment, DeploymentGuardrails,
};

use crate::passthrough_reply::hooks::{ReplyHooks, ReplyScope, UpstreamView};

pub(super) const EVENT_STREAM: &str = "application/vnd.amazon.eventstream";

// JSON for the tests through serde_json's parser, so no banned object path reaches the lint table
pub(super) fn value(text: &str) -> JsonValue {
    serde_json::from_str(text).expect("the test JSON")
}

pub(super) fn object(text: &str) -> JsonMap {
    serde_json::from_str(text).expect("a JSON object")
}

pub(super) fn request(provider: &str, endpoint: &str) -> JsonMap {
    let mut data = object(r#"{"model": "claude"}"#);
    let provider = JsonValue::String(provider.to_owned());
    data.insert("custom_llm_provider".to_owned(), provider);
    data.insert(
        "endpoint".to_owned(),
        JsonValue::String(endpoint.to_owned()),
    );
    data
}

pub(super) fn pairs(entries: &[(&str, &str)]) -> Vec<(String, String)> {
    entries
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

pub(super) fn caller() -> UserAPIKeyAuth {
    let fields: BTreeMap<String, JsonData> = BTreeMap::new();
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the caller auth constructs")
}

#[derive(serde::Serialize)]
struct TextDelta<'text> {
    text: &'text str,
}

#[derive(serde::Serialize)]
struct DeltaEvent<'text> {
    delta: TextDelta<'text>,
}

// One Converse stream text delta as Bedrock frames it
pub(super) fn delta_frame(text: &str) -> Vec<u8> {
    let event = DeltaEvent {
        delta: TextDelta { text },
    };
    let payload = serde_json::to_vec(&event).expect("the delta serializes");
    let message = Message::new(payload)
        .add_header(Header::new(
            ":event-type",
            FrameValue::String(StrBytes::from("contentBlockDelta")),
        ))
        .add_header(Header::new(
            ":message-type",
            FrameValue::String(StrBytes::from("event")),
        ));
    let mut frame = Vec::new();
    write_message_to(&message, &mut frame).expect("writes a frame");
    frame
}

pub(super) fn holds(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

pub(super) async fn body_of(response: Response) -> Bytes {
    to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body reads")
}

pub(super) fn header_of<'response>(
    response: &'response Response,
    name: &str,
) -> Option<&'response str> {
    response
        .headers()
        .get(name)
        .map(|value| value.to_str().expect("visible text"))
}

pub(super) enum Success {
    Echo,
    Answer(JsonValue),
    Raise,
}

// ProxyLogging's two reply calls, recorded
pub(super) struct RecordingHooks {
    pub(super) headers: BTreeMap<String, String>,
    pub(super) success: Success,
    pub(super) bodies: Mutex<Vec<JsonValue>>,
    pub(super) header_statuses: Mutex<Vec<u16>>,
}

impl RecordingHooks {
    pub(super) fn answering(success: Success, headers: &[(&str, &str)]) -> Self {
        Self {
            headers: pairs(headers).into_iter().collect(),
            success,
            bodies: Mutex::new(Vec::new()),
            header_statuses: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn bodies(&self) -> Vec<JsonValue> {
        self.bodies.lock().expect("not poisoned").clone()
    }

    pub(super) fn header_statuses(&self) -> Vec<u16> {
        self.header_statuses.lock().expect("not poisoned").clone()
    }
}

#[async_trait]
impl ReplyHooks for RecordingHooks {
    async fn response_headers(
        &self,
        _data: &JsonMap,
        _key: &UserAPIKeyAuth,
        upstream: UpstreamView<'_>,
        _request_headers: &BTreeMap<String, String>,
    ) -> BTreeMap<String, String> {
        self.header_statuses
            .lock()
            .expect("not poisoned")
            .push(upstream.status);
        self.headers.clone()
    }

    async fn success_json(
        &self,
        _data: &JsonMap,
        _key: &UserAPIKeyAuth,
        body: JsonValue,
    ) -> Result<JsonValue, ProxyHookError> {
        self.bodies.lock().expect("not poisoned").push(body.clone());
        match &self.success {
            Success::Echo => Ok(body),
            Success::Answer(answer) => Ok(answer.clone()),
            Success::Raise => Err(ProxyHookError::Http {
                status: 400,
                detail: "blocked".to_owned(),
            }),
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the de-anonymize hook failed")]
pub(super) struct HookFailure;

// B3678's post_call_success_hook stand-in: answers every text block with the replacement
pub(super) struct ReplacingHook {
    pub(super) replacement: String,
    pub(super) calls: Mutex<usize>,
}

impl ReplacingHook {
    pub(super) fn new(replacement: &str) -> Self {
        Self {
            replacement: replacement.to_owned(),
            calls: Mutex::new(0),
        }
    }

    pub(super) fn calls(&self) -> usize {
        *self.calls.lock().expect("not poisoned")
    }
}

impl PostCallSuccessHook for ReplacingHook {
    type Error = HookFailure;

    fn post_call_success_hook(
        &self,
        _data: &BTreeMap<String, GuardrailValue>,
        _user_api_key_dict: &BTreeMap<String, GuardrailValue>,
        _response: GuardrailValue,
    ) -> impl Future<Output = Result<GuardrailValue, Self::Error>> + Send {
        let mut calls = self.calls.lock().expect("not poisoned");
        *calls = calls.saturating_add(1);
        let block = GuardrailValue::Object(BTreeMap::from([(
            "text".to_owned(),
            GuardrailValue::Text(self.replacement.clone()),
        )]));
        let message = GuardrailValue::Object(BTreeMap::from([
            (
                "role".to_owned(),
                GuardrailValue::Text("assistant".to_owned()),
            ),
            ("content".to_owned(), GuardrailValue::Array(vec![block])),
        ]));
        let output = GuardrailValue::Object(BTreeMap::from([("message".to_owned(), message)]));
        ready(Ok(GuardrailValue::Object(BTreeMap::from([
            ("output".to_owned(), output),
            (
                "stopReason".to_owned(),
                GuardrailValue::Text("end_turn".to_owned()),
            ),
        ]))))
    }
}

// Everything a ReplyScope borrows, owned by the test
pub(super) struct Fixture {
    pub(super) data: JsonMap,
    pub(super) key: UserAPIKeyAuth,
    pub(super) request_headers: BTreeMap<String, String>,
    pub(super) hooks: RecordingHooks,
    pub(super) hook: ReplacingHook,
}

impl Fixture {
    pub(super) fn new(data: JsonMap, hooks: RecordingHooks) -> Self {
        Self {
            data,
            key: caller(),
            request_headers: BTreeMap::new(),
            hooks,
            hook: ReplacingHook::new("World"),
        }
    }

    pub(super) fn scope(
        &self,
        guardrail_runs: bool,
    ) -> ReplyScope<'_, RecordingHooks, ReplacingHook> {
        ReplyScope {
            data: &self.data,
            key: &self.key,
            request_headers: &self.request_headers,
            guardrail_runs,
            hooks: &self.hooks,
            de_anonymize: &self.hook,
        }
    }
}

// A registered guardrail that runs for post_call when the request lists its name, like a guardrail with an event hook
pub(super) struct ListedGuardrail {
    pub(super) name: &'static str,
}

impl GuardrailCallback for ListedGuardrail {
    fn guardrail_name(&self) -> Option<&str> {
        Some(self.name)
    }

    fn run_in_parallel(&self) -> bool {
        false
    }

    fn scan_raw_request(&self) -> bool {
        false
    }

    fn use_native_during_call_hook(&self) -> bool {
        false
    }

    fn event_hook_is_set(&self) -> bool {
        true
    }

    fn moderation_check(&self) -> Option<&str> {
        None
    }

    fn should_run_guardrail(
        &self,
        data: &JsonMap,
        event: GuardrailEvent,
    ) -> Result<bool, GuardrailGateError> {
        let listed = data
            .get("metadata")
            .and_then(|metadata| metadata.get("guardrails"))
            .and_then(JsonValue::as_array)
            .is_some_and(|names| names.iter().any(|name| name.as_str() == Some(self.name)));
        Ok(event == GuardrailEvent::PostCall && listed)
    }

    fn mark_pre_call_hook_ran(&self, _data: &mut JsonMap) {}
}

pub(super) struct Registered {
    pub(super) guardrail: Option<ListedGuardrail>,
}

impl ProxyCallback for Registered {
    fn overrides(&self) -> HookOverrides {
        HookOverrides::default()
    }

    fn class_name(&self) -> &'static str {
        "Registered"
    }

    fn is_base_logger(&self) -> bool {
        false
    }

    fn enforces_request_content(&self) -> bool {
        false
    }

    fn use_native_lifecycle_hooks(&self) -> bool {
        false
    }

    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        self.guardrail
            .as_ref()
            .map(|guardrail| -> &dyn GuardrailCallback { guardrail })
    }
}

pub(super) fn registered(guardrail: Option<&'static str>) -> Arc<dyn ProxyCallback> {
    Arc::new(Registered {
        guardrail: guardrail.map(|name| ListedGuardrail { name }),
    })
}

// A router whose one deployment carries model-level guardrails
pub(super) struct GuardedDeployment {
    pub(super) guardrails: JsonValue,
}

impl DeploymentGuardrails for GuardedDeployment {
    fn get_deployment(&self, _model_id: &str) -> Option<Deployment> {
        Some(Deployment {
            guardrails: Some(self.guardrails.clone()),
        })
    }

    fn get_model_list(&self, _model_name: &str, _team_id: Option<&str>) -> Vec<Deployment> {
        vec![Deployment {
            guardrails: Some(self.guardrails.clone()),
        }]
    }
}
