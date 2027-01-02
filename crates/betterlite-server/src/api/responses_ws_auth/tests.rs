#![cfg(test)]

use async_trait::async_trait;
use axum::extract::OriginalUri;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::{ApiLimitError, ApiLimits};
use betterlite_core::api::responses_ws_auth::{FirstError, Status};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use http::{Method, Request};
use rstest::rstest;
use serde_json::Number;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::{Instant, sleep};

use super::{
    Access, AdmissionError, Call, Failure, Gateway, Services, Socket, SocketError,
    decode_responses_ws_auth, protocol, scope_path,
};
use crate::app::inference::pre_call::pre_call_step;
use crate::pre_call::failure::PreCallError;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::routes::tests::{empty_config, state_for};

pub(super) mod network;
mod router_walk;
mod wiring;

const FLAT: &str = r#"{"type":"response.create","model":"gpt-4o","extra":"keep"}"#;
const CREATE: &str = r#"{"type":"response.create"}"#;
const INVALID: &str = "invalid_request_error";

#[derive(Debug, PartialEq, Eq)]
enum Event {
    Access(String),
    PreCall(String),
    Route(String),
    Log(&'static str),
    Text(String),
    Hook(String),
    Close(u16, String),
}

#[derive(Default)]
enum Mode {
    #[default]
    Normal,
    Slow,
    Disconnect,
    Broken,
    Denied,
    Raised(Status),
    Returned,
}

#[derive(Default)]
pub(super) struct Trace {
    events: Mutex<Vec<Event>>,
    data: Mutex<Object>,
    mode: Mode,
    fail_write: bool,
    text: String,
}

impl Trace {
    fn record(&self, event: Event) {
        self.events.lock().unwrap().push(event);
    }
    fn observed(&self) -> Vec<Event> {
        self.events.lock().unwrap().drain(..).collect()
    }
    async fn drive(self: &Arc<Self>, query: Option<&str>) {
        let config = empty_config();
        let server = state_for(&config);
        let gateway = Gateway {
            access: Access {
                master: true,
                custom: None,
                settings: config.sections.responses_ws_auth,
            },
            limits: ApiLimits::default(),
            pre_call: Arc::new(RecordedStep {
                trace: Arc::clone(self),
                step: pre_call_step(&server),
            }),
            services: Arc::<Self>::clone(self),
        };
        let request = Request::get("/responses?source=client")
            .header("host", "local.test")
            .header("x-original", "present")
            .body(())
            .unwrap();
        let auth = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
        Box::pin(gateway.session(
            Arc::<Self>::clone(self),
            request.into_parts().0,
            auth,
            query.map(str::to_owned),
        ))
        .await;
    }
}

struct RecordedStep {
    trace: Arc<Trace>,
    step: Arc<dyn PreCall<UserAPIKeyAuth>>,
}

#[async_trait]
impl PreCall<UserAPIKeyAuth> for RecordedStep {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Result<PreCallOutput, PreCallError> {
        assert_eq!(input.route_type, RouteType::ResponsesWebsocket);
        assert_eq!(input.request.method, Method::POST);
        assert_eq!(input.request.uri.path(), "/v1/responses");
        assert_eq!(input.request.headers.get("x-original").unwrap(), "present");
        assert_eq!(
            input.request.extensions.get::<OriginalUri>().unwrap().0,
            "ws://local.test/responses?source=client"
        );
        assert_eq!(input.data.get("first_message").unwrap(), &self.trace.text);
        assert!(!input.data.contains_key("input"));
        self.trace
            .record(Event::PreCall(input.model.unwrap_or_default().to_owned()));
        self.step.pre_call(input).await
    }
}

#[async_trait]
impl Socket for Trace {
    async fn receive(&self) -> Result<String, SocketError> {
        match self.mode {
            Mode::Slow => sleep(Duration::from_secs(31)).await,
            Mode::Disconnect => return Err(SocketError::Disconnected),
            Mode::Broken => return Err(SocketError::Binary),
            Mode::Normal | Mode::Denied | Mode::Returned | Mode::Raised(_) => {}
        }
        Ok(self.text.clone())
    }
    async fn send(&self, text: &str) -> Result<(), SocketError> {
        self.record(Event::Text(text.to_owned()));
        if self.fail_write {
            Err(SocketError::Disconnected)
        } else {
            Ok(())
        }
    }
    async fn close(&self, code: u16, reason: &str) {
        self.record(Event::Close(code, reason.to_owned()));
    }
}

#[async_trait]
impl Services for Trace {
    async fn authorize(
        &self,
        request: &Request<bytes::Bytes>,
        _key: &mut UserAPIKeyAuth,
    ) -> Result<(), AdmissionError> {
        self.record(Event::Access(
            String::from_utf8(request.body().to_vec()).unwrap(),
        ));
        if matches!(self.mode, Mode::Denied) {
            return Err(AdmissionError::Unavailable);
        }
        Ok(())
    }
    async fn route_request(&self, call: &Call) -> Result<Option<Failure>, Failure> {
        assert_eq!(call.route_type, RouteType::ResponsesWebsocket);
        assert_eq!(call.data.get("first_message").unwrap(), &self.text);
        *self.data.lock().unwrap() = call.data.clone();
        self.record(Event::Route(
            call.data.get("model").unwrap().as_str().unwrap().to_owned(),
        ));
        match &self.mode {
            Mode::Raised(status) => Err(Failure {
                status: status.clone(),
                message: "upstream failed".to_owned(),
            }),
            Mode::Returned => Ok(Some(Failure {
                status: Status::Integer(500),
                message: "returned failure".to_owned(),
            })),
            Mode::Slow | Mode::Broken | Mode::Disconnect | Mode::Normal | Mode::Denied => Ok(None),
        }
    }
    async fn failed(&self, call: &mut Call, failure: &Failure) {
        assert_eq!(call.data.get("first_message").unwrap(), &self.text);
        self.record(Event::Hook(failure.message.clone()));
    }
    fn log(&self, message: &'static str) {
        self.record(Event::Log(message));
    }
}

fn trace(text: &str, mode: Mode, fail_write: bool) -> Arc<Trace> {
    Arc::new(Trace {
        text: text.to_owned(),
        mode,
        fail_write,
        events: Mutex::default(),
        data: Mutex::default(),
    })
}

fn error_frame(message: &str) -> Event {
    Event::Text(format!(
        r#"{{"type": "error", "error": {{"type": "{INVALID}", "message": "{message}"}}}}"#
    ))
}

#[tokio::test]
async fn synthetic_request_order() {
    let session = trace(&format!("  {FLAT} "), Mode::Normal, false);
    session.drive(None).await;
    assert_eq!(
        session.observed(),
        [
            Event::Access(r#"{"model": "gpt-4o"}"#.to_owned()),
            Event::PreCall("gpt-4o".to_owned()),
            Event::Route("gpt-4o".to_owned()),
        ]
    );
}

#[rstest]
#[case::nested(r#"{"model":"nested"}"#, "nested")]
#[case::null(r#"{"model":null}"#, "top")]
#[case::empty(r#"{"model":""}"#, "top")]
#[case::scalar("1", "top")]
#[case::array("[]", "top")]
fn nested_model_precedence(#[case] nested: &str, #[case] expected: &str) {
    let frame = format!(r#"{{"type":"response.create","model":"top","response":{nested}}}"#);
    let decoded = decode_responses_ws_auth(frame.as_bytes(), &ApiLimits::default()).unwrap();
    assert_eq!(decoded.model, Some(Json::Text(expected.to_owned())));
}

#[tokio::test]
async fn missing_model_close() {
    let session = trace(CREATE, Mode::Normal, false);
    session.drive(None).await;
    assert_eq!(
        session.observed(),
        [
            error_frame(
                "No model provided. Supply ?model=<model> in the URL or include 'model' in the first response.create event."
            ),
            Event::Close(1008, "No model provided".to_owned())
        ]
    );
}

#[tokio::test]
async fn malformed_first_frame() {
    let session = trace("{", Mode::Normal, false);
    session.drive(Some("gpt-4o")).await;
    assert_eq!(
        session.observed(),
        [
            error_frame("First message is not valid JSON."),
            Event::Close(1008, "Invalid JSON in first message".to_owned())
        ]
    );
}

#[rstest]
#[case::scalar("1")]
#[case::array("[]")]
#[case::done(r#"{"type":"response.done"}"#)]
#[case::missing("{}")]
#[tokio::test]
async fn wrong_first_frame_type(#[case] text: &str) {
    let session = trace(text, Mode::Normal, false);
    session.drive(Some("gpt-4o")).await;
    assert_eq!(
        session.observed(),
        [
            error_frame("First message must be a response.create JSON object."),
            Event::Close(1008, "Invalid first message".to_owned())
        ]
    );
}

#[rstest]
#[case::provided(CREATE)]
#[case::conflict(r#"{"type":"response.create","model":"frame-model"}"#)]
#[tokio::test]
async fn query_model_skips_first_auth(#[case] text: &str) {
    let session = trace(text, Mode::Denied, false);
    session.drive(Some("gpt-4o")).await;
    assert_eq!(
        session.observed(),
        [
            Event::PreCall("gpt-4o".to_owned()),
            Event::Route("gpt-4o".to_owned())
        ]
    );
    let empty = trace(
        r#"{"type":"response.create","model":"frame-model"}"#,
        Mode::Normal,
        false,
    );
    empty.drive(Some("")).await;
    assert_eq!(
        empty.observed(),
        [
            Event::Access(r#"{"model": "frame-model"}"#.to_owned()),
            Event::PreCall("frame-model".to_owned()),
            Event::Route("frame-model".to_owned())
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn first_frame_timeout() {
    let session = trace(FLAT, Mode::Slow, false);
    let start = Instant::now();
    session.drive(None).await;
    assert_eq!(start.elapsed(), Duration::from_secs(30));
    assert_eq!(
        session.observed(),
        [Event::Close(
            1008,
            "Timed out waiting for first message".to_owned()
        )]
    );
}

#[tokio::test]
async fn first_receive_disconnect() {
    let session = trace("", Mode::Disconnect, false);
    session.drive(None).await;
    assert!(session.observed().is_empty());
}

#[tokio::test]
async fn first_receive_internal_error() {
    let session = trace("", Mode::Broken, false);
    session.drive(None).await;
    assert_eq!(
        session.observed(),
        [
            Event::Log("Responses WebSocket error reading first message"),
            Event::Close(1011, "Internal server error".to_owned())
        ]
    );
}

#[rstest]
#[case::nested(r#""input":"top","previous_response_id":"resp_top","response":{"input":"nested","previous_response_id":"resp_nested"}"#,Some("nested"),Some("resp_nested"))]
#[case::nulls(r#""input":"top","previous_response_id":"resp_top","response":{"input":null,"previous_response_id":null}"#,Some("top"),Some("resp_top"))]
#[case::absent(
    r#""input":"top","previous_response_id":"resp_top","response":{}"#,
    Some("top"),
    Some("resp_top")
)]
#[case::omitted(r#""input":null,"previous_response_id":null"#, None, None)]
#[case::invalid_input(r#""input":7,"previous_response_id":"resp_top""#, None, None)]
#[case::invalid_id(r#""input":"top","previous_response_id":9"#, None, None)]
#[case::recursive(r#""input":"top","response":{"response":{"input":7}}"#, None, None)]
#[case::empty(r#""input":"top","response":{"input":""}"#, Some(""), None)]
#[tokio::test]
async fn route_hints_retained(
    #[case] fields: &str,
    #[case] input: Option<&str>,
    #[case] previous: Option<&str>,
) {
    let text = format!(r#"{{"type":"response.create","extra":"discard-me",{fields}}}"#);
    let session = trace(&text, Mode::Normal, false);
    session.drive(Some("gpt-4o")).await;
    assert_eq!(
        session.observed(),
        [
            Event::PreCall("gpt-4o".to_owned()),
            Event::Route("gpt-4o".to_owned())
        ]
    );
    let data = session.data.lock().unwrap();
    assert_eq!(data.get("input"), input.map(JsonValue::from).as_ref());
    assert_eq!(
        data.get("previous_response_id"),
        previous.map(JsonValue::from).as_ref()
    );
    assert!(!data.contains_key("extra"));
    assert!(!data.contains_key("response"));
}

#[test]
fn numeric_model_and_list_input() {
    let text = br#"{"type":"response.create","model":1,"input":[{"a":1}]}"#;
    let decoded = decode_responses_ws_auth(text, &ApiLimits::default()).unwrap();
    assert_eq!(decoded.model, Some(Json::Number(Number::from(1_u8))));
    assert_eq!(
        serde_json::to_string(&decoded.hints).unwrap(),
        r#"{"input":[{"a":1}]}"#
    );
}

#[rstest]
#[case::absent("{}", false)]
#[case::off(
    "{enable_jwt_auth: false, enable_oauth2_auth: false, enable_oauth2_proxy_auth: false}",
    false
)]
#[case::master("{master_key: sk-master}", true)]
#[case::jwt("{enable_jwt_auth: true}", true)]
#[case::oauth("{enable_oauth2_auth: true}", true)]
#[case::proxy("{enable_oauth2_proxy_auth: true}", true)]
#[case::custom_default("{master_key: sk-master, custom_auth: example.auth}", false)]
#[case::custom_off(
    "{master_key: sk-master, custom_auth: example.auth, custom_auth_run_common_checks: false}",
    false
)]
#[case::custom_on(
    "{master_key: sk-master, custom_auth: example.auth, custom_auth_run_common_checks: true}",
    true
)]
#[case::no_mode(
    "{custom_auth: example.auth, custom_auth_run_common_checks: true}",
    false
)]
fn model_access_gates(#[case] general: &str, #[case] expected: bool) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!("general_settings: {general}"))
    .unwrap();
    assert_eq!(Access::from(&config).enabled(), expected);
    assert_eq!(scope_path(None), "/v1/responses");
    assert_eq!(scope_path(Some("")), "/v1/responses");
    assert_eq!(scope_path(Some("/other")), "/other");
}

#[rstest]
#[case::sent(false)]
#[case::lost(true)]
#[tokio::test]
async fn precall_error_frame(#[case] fail_write: bool) {
    let session = trace(FLAT, Mode::Denied, fail_write);
    session.drive(None).await;
    assert_eq!(
        session.observed(),
        [
            Event::Access(r#"{"model": "gpt-4o"}"#.to_owned()),
            Event::Log("Responses WebSocket pre-call error"),
            error_frame("Model access checks unavailable"),
            Event::Close(1008, "Pre-call error".to_owned())
        ]
    );
}

#[rstest]
#[case::many(Some(" beta , responses.v1 "), Some("beta"))]
#[case::empty(Some(", ,"), None)]
#[case::blank(Some("  "), None)]
#[case::absent(None, None)]
#[case::credential(
    Some(" , openai-insecure-api-key.fixed-key, beta"),
    Some("openai-insecure-api-key.fixed-key")
)]
fn subprotocol_selection(#[case] input: Option<&str>, #[case] expected: Option<&str>) {
    assert_eq!(protocol(input), expected);
}

#[rstest]
#[case::rate("429", 429, "rate_limit_exceeded")]
#[case::bad("400", 400, INVALID)]
#[case::budget("422", 422, INVALID)]
#[case::upper("499", 499, INVALID)]
#[case::below("399", 399, "server_error")]
#[case::internal("500", 500, "server_error")]
#[case::unavailable("503", 503, "server_error")]
#[case::redirect("300", 300, "server_error")]
#[case::above("600", 600, "server_error")]
#[case::missing("null", 500, "server_error")]
#[case::string(r#""429""#, 500, "server_error")]
#[case::boolean("true", 500, "server_error")]
#[tokio::test]
async fn failure_frame_statuses(#[case] raw: &str, #[case] status: i64, #[case] kind: &str) {
    let session = trace(
        FLAT,
        Mode::Raised(serde_json::from_str(raw).unwrap()),
        false,
    );
    session.drive(Some("gpt-4o")).await;
    let text = format!(
        r#"{{"type": "error", "status": {status}, "error": {{"type": "{kind}", "message": "upstream failed"}}}}"#
    );
    assert_eq!(
        session.observed(),
        [
            Event::PreCall("gpt-4o".to_owned()),
            Event::Route("gpt-4o".to_owned()),
            Event::Log("Responses WebSocket error"),
            Event::Text(text),
            Event::Hook("upstream failed".to_owned()),
            Event::Close(1011, "Internal server error".to_owned())
        ]
    );
}

#[tokio::test]
async fn returned_failure_drop() {
    let session = trace(FLAT, Mode::Returned, false);
    session.drive(Some("gpt-4o")).await;
    assert_eq!(
        session.observed(),
        [
            Event::PreCall("gpt-4o".to_owned()),
            Event::Route("gpt-4o".to_owned()),
            Event::Hook("returned failure".to_owned())
        ]
    );
}

#[test]
fn replays_corpus() {
    let limits = ApiLimits {
        max_json_bytes: 64,
        max_event_bytes: 64,
        max_items: 4,
    };
    let invalid = include_bytes!("../../../fuzz/corpus/responses_ws_auth/malformed");
    let nested = include_bytes!("../../../fuzz/corpus/responses_ws_auth/nested");
    let large = include_bytes!("../../../fuzz/corpus/responses_ws_auth/oversized");
    assert!(matches!(
        decode_responses_ws_auth(invalid, &limits),
        Err(FirstError::Invalid(_))
    ));
    assert_eq!(
        decode_responses_ws_auth(nested, &limits).unwrap().model,
        Some(Json::Text("gpt-4o".to_owned()))
    );
    let error = decode_responses_ws_auth(large, &limits).unwrap_err();
    assert_eq!(error.reason(), "request_too_large");
    assert!(matches!(
        error,
        FirstError::Limit(ApiLimitError::JsonTooLarge {
            observed: 65,
            limit: 64
        })
    ));
    let exact = format!("{CREATE:<64}");
    decode_responses_ws_auth(exact.as_bytes(), &limits).unwrap();
    assert!(matches!(
        decode_responses_ws_auth(&[0_u8; 65], &limits),
        Err(FirstError::Limit(_))
    ));
}

#[rstest]
#[case::short("/responses")]
#[case::versioned("/v1/responses")]
#[tokio::test]
async fn model_in_first_frame(#[case] path: &str) {
    network::routed(path).await;
}

#[rstest]
#[case::short("/responses")]
#[case::versioned("/v1/responses")]
#[tokio::test]
async fn route_aliases(#[case] path: &str) {
    network::accepted(path).await;
}

#[rstest]
#[case::short("/responses")]
#[case::versioned("/v1/responses")]
#[tokio::test]
async fn auth_missing(#[case] path: &str) {
    network::denied(path, None, "No API key provided").await;
}

#[rstest]
#[case::short("/responses")]
#[case::versioned("/v1/responses")]
#[tokio::test]
async fn auth_invalid(#[case] path: &str) {
    network::denied(
        path,
        Some("Basic wrong-format"),
        "Invalid Authorization header format",
    )
    .await;
}

#[tokio::test]
async fn invalid_precall_model() {
    let session = trace(
        r#"{"type":"response.create","model":1}"#,
        Mode::Normal,
        false,
    );
    session.drive(None).await;
    assert_eq!(
        session.observed(),
        [
            Event::Access(r#"{"model": 1}"#.to_owned()),
            Event::PreCall(String::new()),
            Event::Log("Responses WebSocket pre-call error"),
            error_frame("'model' must be a string."),
            Event::Close(1008, "Pre-call error".to_owned())
        ]
    );
}

#[tokio::test]
async fn failed_error_write() {
    let session = trace(FLAT, Mode::Raised(Status::Integer(500)), true);
    session.drive(None).await;
    assert!(session.observed().ends_with(&[
        Event::Hook("upstream failed".to_owned()),
        Event::Close(1011, "Internal server error".to_owned())
    ]));
}
