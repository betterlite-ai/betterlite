use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rstest::rstest;

use super::support::{
    CallLog, FakeLogger, Fixture, bare_request, correlation, parse, payload, state,
};
use crate::callback_logger::CallbackLogger;
use crate::callback_logger::error::LoggerError;
use crate::callback_logger::event::LoggerEvent;
use crate::logging_state::LoggingState;
use crate::logging_success::handler::async_success_handler;
use crate::logging_success::payload_state::set_standard_logging_object;
use crate::logging_success::prepare::prepare;
use crate::logging_success::recognized::is_recognized_call_type;
use crate::logging_success::types::SuccessResult;
use crate::registry::Registration;
use crate::registry::identity::CallbackIdentity;
use crate::registry::phases::CallbackList;
use crate::registry::sink::CallbackSink;

const IMAGE: &str = r#"{"created": 1, "data": [{"url": "https://images.example/1.png"}],
  "_hidden_params": {"response_cost": 0.04, "model_id": "deployment-7", "api_base": "https://api.openai.com/v1"}}"#;
const RESPONSE: &str = r#"{"id": "resp_1", "object": "response", "created_at": 1, "output": []}"#;
const DELETED: &str = r#"{"id": "resp_1", "object": "response", "deleted": true}"#;

fn logged(result: SuccessResult) -> (Fixture, LoggingState) {
    let fixture = Fixture::new();
    let mut log = state(Some(false));
    "aimage_generation".clone_into(&mut log.call_type);
    prepare(&fixture.handler(), &mut log, &bare_request(result)).unwrap();
    (fixture, log)
}

fn hidden_params(log: &LoggingState) -> Option<&Json> {
    match log.litellm_params.get("metadata") {
        Some(Json::Object(metadata)) => metadata.get("hidden_params"),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => None,
    }
}

#[rstest]
#[case::image_generation("aimage_generation")]
#[case::transcription("atranscription")]
#[case::unknown_call_type("not_a_call")]
fn typed_result_is_recognized_for_every_call_type(#[case] call_type: &str) {
    let result = SuccessResult::Typed(parse(IMAGE));
    assert!(is_recognized_call_type(&result, call_type));
}

#[test]
fn typed_result_builds_a_payload_and_takes_its_hidden_cost() {
    let (fixture, log) = logged(SuccessResult::Typed(parse(IMAGE)));
    assert_eq!(fixture.builder.builds(), 1);
    assert_eq!(
        log.model_call_details.get("response_cost"),
        Some(&parse("0.04"))
    );
}

#[test]
fn typed_result_hands_its_model_id_and_api_base_to_the_payload_hidden_params() {
    let (_fixture, log) = logged(SuccessResult::Typed(parse(IMAGE)));
    let Some(Json::Object(hidden)) = hidden_params(&log) else {
        panic!("a typed result's hidden params reach the metadata");
    };
    assert_eq!(
        hidden.get("model_id"),
        Some(&Json::Text("deployment-7".to_owned()))
    );
    assert_eq!(
        hidden.get("api_base"),
        Some(&Json::Text("https://api.openai.com/v1".to_owned()))
    );
}

// DeleteResponseResult is a pydantic model LiteLLM neither recognizes nor reads as a dict, so a failed attempt's stored payload goes with it
#[rstest]
#[case::async_delete("adelete_responses", Some(false), DELETED, false)]
#[case::sync_delete("delete_responses", None, DELETED, false)]
#[case::streamed_delete("adelete_responses", Some(true), DELETED, true)]
#[case::unlogged_read("aget_responses", Some(false), "null", true)]
fn delete_result_builds_no_standard_payload(
    #[case] call_type: &str,
    #[case] stream: Option<bool>,
    #[case] answered: &str,
    #[case] kept: bool,
) {
    let fixture = Fixture::new();
    let mut log = state(stream);
    call_type.clone_into(&mut log.call_type);
    set_standard_logging_object(&mut log, Some(&payload())).unwrap();
    let request = bare_request(SuccessResult::Other(parse(answered)));
    prepare(&fixture.handler(), &mut log, &request).unwrap();
    assert_eq!(fixture.builder.builds(), 0);
    assert_eq!(
        log.model_call_details
            .contains_key("standard_logging_object"),
        kept
    );
}

// a 500 stored its failure payload on the shared logging object, and the retried delete logs its own
#[tokio::test]
async fn a_delete_retried_after_a_failure_logs_its_own_payload() {
    let mut fixture = Fixture::new();
    let mut built = payload();
    built.litellm_call_id = Some(String::from("call-1"));
    fixture.builder.set_payload(built);
    let seen = register_call_ids(&mut fixture, "langfuse");
    let mut log = state(Some(false));
    "adelete_responses".clone_into(&mut log.call_type);
    let mut failed = payload();
    failed.litellm_call_id = Some(String::from("failed-attempt"));
    set_standard_logging_object(&mut log, Some(&failed)).unwrap();
    let request = bare_request(SuccessResult::Other(parse(r#"{"deleted": true}"#)));
    let mut context = correlation();
    async_success_handler(&fixture.handler(), &mut log, &mut context, &request).await;
    let ids = seen.0.lock().unwrap().clone();
    assert_eq!(ids, [Some(String::from("call-1"))]);
}

#[test]
fn typed_json_logged_as_other_builds_no_hidden_params() {
    let (fixture, log) = logged(SuccessResult::Other(parse(IMAGE)));
    assert_eq!(fixture.builder.builds(), 1);
    assert!(hidden_params(&log).is_none());
    assert_eq!(
        log.model_call_details.get("response_cost"),
        Some(&Json::Null)
    );
}

// every logger of one delete dispatch reads the same payload, built once and never stored
#[tokio::test]
async fn delete_dispatch_builds_one_payload_for_every_logger() {
    let mut fixture = Fixture::new();
    let calls = Arc::new(CallLog::default());
    fixture.add(&Arc::new(FakeLogger::new("first", &calls)));
    fixture.add(&Arc::new(FakeLogger::new("second", &calls)));
    let mut log = state(Some(false));
    "adelete_responses".clone_into(&mut log.call_type);
    let deleted = parse(r#"{"id": "resp_1", "object": "response", "deleted": true}"#);
    let request = bare_request(SuccessResult::Other(deleted));
    let mut context = correlation();
    async_success_handler(&fixture.handler(), &mut log, &mut context, &request).await;
    let logged = ["async_log_success_event", "async_log_success_event"];
    assert_eq!(calls.events(), logged);
    assert_eq!(fixture.builder.builds(), 1);
    assert!(
        !log.model_call_details
            .contains_key("standard_logging_object")
    );
}

// the limiters settle from the event's call id, so an excluded litellm_call_id leaves only the other loggers' payloads
#[rstest]
#[case::delete_limiter(
    "adelete_responses",
    "_PROXY_MaxParallelRequestsHandler_v3",
    Some("call-1")
)]
#[case::delete_external("adelete_responses", "langfuse", None)]
#[case::get_limiter(
    "aget_responses",
    "_PROXY_MaxParallelRequestsHandler_v3",
    Some("call-1")
)]
#[case::get_external("aget_responses", "langfuse", None)]
#[case::edit_limiter("aimage_edit", "_PROXY_DynamicRateLimitHandlerV3", Some("call-1"))]
#[tokio::test]
async fn an_excluded_call_id_stays_on_the_internal_loggers_payload(
    #[case] call_type: &str,
    #[case] name: &str,
    #[case] expected: Option<&str>,
) {
    let mut fixture = Fixture::new();
    fixture.set_excluded_fields(vec![String::from("litellm_call_id")]);
    let mut built = payload();
    built.litellm_call_id = Some(String::from("call-1"));
    fixture.builder.set_payload(built);
    let seen = register_call_ids(&mut fixture, name);
    let mut log = state(Some(false));
    call_type.clone_into(&mut log.call_type);
    let result = match call_type {
        "adelete_responses" => SuccessResult::Other(parse(r#"{"deleted": true}"#)),
        "aimage_edit" => SuccessResult::Typed(parse(IMAGE)),
        _ => SuccessResult::Typed(parse(RESPONSE)),
    };
    let request = bare_request(result);
    let mut context = correlation();
    async_success_handler(&fixture.handler(), &mut log, &mut context, &request).await;
    let ids = seen.0.lock().unwrap().clone();
    assert_eq!(ids, [expected.map(str::to_owned)]);
}

fn register_call_ids(fixture: &mut Fixture, name: &str) -> Arc<CallIds> {
    let seen = Arc::new(CallIds::default());
    let identity = CallbackIdentity {
        class_name: name.to_owned(),
        attributes: IndexMap::new(),
    };
    let logger: Arc<dyn CallbackLogger> = Arc::new(CallIdLogger {
        name: name.to_owned(),
        seen: Arc::clone(&seen),
    });
    let registration = fixture.register(
        identity,
        CallbackSink::Logger(logger),
        CallbackList::Callbacks,
    );
    assert_eq!(registration, Registration::Registered);
    seen
}

#[derive(Default)]
struct CallIds(Mutex<Vec<Option<String>>>);

// a logger that notes the call id its event payload carries
struct CallIdLogger {
    name: String,
    seen: Arc<CallIds>,
}

#[async_trait]
impl CallbackLogger for CallIdLogger {
    fn callback_name(&self) -> &str {
        &self.name
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        let id = event.payload.litellm_call_id.clone();
        self.seen.0.lock().unwrap().push(id);
        Ok(())
    }
}
