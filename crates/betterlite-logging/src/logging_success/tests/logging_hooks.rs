use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rstest::rstest;

use super::support::{
    CallLog, FakeLogger, Fixture, RecordingCounter, correlation, parse, request, run_once, state,
};
use crate::callback_logger::CallbackLogger;
use crate::callback_logger::error::LoggerError;
use crate::callback_logger::event::{GuardrailRequestSnapshot, LoggerEvent, SuccessCall};
use crate::callback_logger::hook_call::LoggingHookCall;
use crate::logging_success::request_redaction::redacted_messages_json;
use crate::logging_success::types::{SuccessRequest, SuccessResult};
use crate::registry::Registration;
use crate::registry::identity::CallbackIdentity;
use crate::registry::phases::CallbackList;
use crate::registry::sink::CallbackSink;

const ANSWER: &str = r#"{"id":"chatcmpl-1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"answer"}}]}"#;
const REDACTED_ANSWER: &str = r#"{"id":"chatcmpl-1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"redacted-by-litellm"}}]}"#;
const PROMPT: &str = r#"[{"role":"user","content":"secret"}]"#;

type Trail = Arc<Mutex<Vec<String>>>;

struct Delivered {
    call: Option<Arc<SuccessCall>>,
    snapshot: bool,
}

struct HookLogger {
    name: &'static str,
    trail: Trail,
    // Some(gate) makes the logger a guardrail whose logging_only gate answers gate
    gate: Option<bool>,
    message_logging: bool,
    fail: bool,
    seen: Mutex<Vec<(IndexMap<String, Json>, Json)>>,
    delivered: Mutex<Vec<Delivered>>,
}

impl HookLogger {
    fn plain(name: &'static str, trail: &Trail) -> Self {
        Self {
            name,
            trail: Arc::clone(trail),
            gate: None,
            message_logging: true,
            fail: false,
            seen: Mutex::new(Vec::new()),
            delivered: Mutex::new(Vec::new()),
        }
    }

    fn hook(&self, call: LoggingHookCall<'_>) -> Result<(), LoggerError> {
        let LoggingHookCall {
            kwargs,
            result,
            call_type: _,
        } = call;
        self.trail
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!("{}.hook", self.name));
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((kwargs.clone(), result.clone()));
        if self.fail {
            return Err(LoggerError::Delivery {
                callback: self.name.to_owned(),
                message: "the hook raised".to_owned(),
            });
        }
        kwargs.insert(format!("{}_hooked", self.name), Json::Bool(true));
        if let Json::Object(fields) = result {
            fields.insert("hooked_by".to_owned(), Json::Text(self.name.to_owned()));
        }
        Ok(())
    }

    fn deliver(&self, event: &LoggerEvent, call: Option<Arc<SuccessCall>>) {
        self.trail
            .lock()
            .unwrap()
            .push(format!("{}.success", self.name));
        self.delivered.lock().unwrap().push(Delivered {
            call,
            snapshot: event.guardrail_snapshot.is_some(),
        });
    }

    fn seen_result(&self, index: usize) -> Json {
        self.seen.lock().unwrap()[index].1.clone()
    }

    fn seen_kwargs(&self, index: usize) -> IndexMap<String, Json> {
        self.seen.lock().unwrap()[index].0.clone()
    }

    fn delivered_call(&self) -> Arc<SuccessCall> {
        let delivered = self.delivered.lock().unwrap();
        Arc::clone(delivered[0].call.as_ref().unwrap())
    }

    fn delivered_snapshot(&self) -> bool {
        self.delivered.lock().unwrap()[0].snapshot
    }
}

#[async_trait]
impl CallbackLogger for HookLogger {
    fn callback_name(&self) -> &str {
        self.name
    }

    fn message_logging(&self) -> bool {
        self.message_logging
    }

    fn is_custom_guardrail(&self) -> bool {
        self.gate.is_some()
    }

    fn runs_logging_hook(&self, _kwargs: &IndexMap<String, Json>) -> Result<bool, LoggerError> {
        Ok(self.gate.unwrap_or(true))
    }

    fn logging_hook(&self, call: LoggingHookCall<'_>) -> Result<(), LoggerError> {
        self.hook(call)
    }

    async fn async_logging_hook(&self, call: LoggingHookCall<'_>) -> Result<(), LoggerError> {
        self.hook(call)
    }

    fn reads_call_details(&self) -> bool {
        true
    }

    fn log_success_event(&self, event: &LoggerEvent) -> Result<(), LoggerError> {
        self.deliver(event, None);
        Ok(())
    }

    async fn async_log_success_call(
        &self,
        event: Arc<LoggerEvent>,
        call: Arc<SuccessCall>,
    ) -> Result<(), LoggerError> {
        self.deliver(&event, Some(call));
        Ok(())
    }
}

fn add(fixture: &mut Fixture, logger: &Arc<HookLogger>) {
    let identity = CallbackIdentity {
        class_name: logger.name.to_owned(),
        attributes: IndexMap::new(),
    };
    let handle: Arc<dyn CallbackLogger> = Arc::<HookLogger>::clone(logger);
    let registration = fixture.register(
        identity,
        CallbackSink::Logger(handle),
        CallbackList::Callbacks,
    );
    assert_eq!(registration, Registration::Registered);
}

fn answered() -> SuccessRequest {
    let mut answered = request(SuccessResult::Chat(parse(ANSWER)));
    answered.guardrail_snapshot = Some(Arc::new(GuardrailRequestSnapshot {
        body: IndexMap::new(),
        fingerprint: "fingerprint-1".to_owned(),
    }));
    answered
}

async fn run(path: &str, fixture: &Fixture) {
    let mut state = state(Some(false));
    state
        .model_call_details
        .insert("messages".to_owned(), parse(PROMPT));
    let mut correlation = correlation();
    run_once(
        path,
        &fixture.handler(),
        &mut state,
        &mut correlation,
        &answered(),
    )
    .await;
}

fn trail(trail: &Trail) -> Vec<String> {
    trail.lock().unwrap().clone()
}

fn hooked(answer: &str, by: &str) -> Json {
    let mut hooked = parse(answer);
    if let Json::Object(fields) = &mut hooked {
        fields.insert("hooked_by".to_owned(), Json::Text(by.to_owned()));
    }
    hooked
}

#[rstest]
#[case::sync("sync")]
#[case::async_path("async")]
#[tokio::test]
async fn logging_hook_runs_before_delivery_and_edits_the_call_for_later_callbacks(
    #[case] path: &str,
) {
    let order = Trail::default();
    let first = Arc::new(HookLogger::plain("first", &order));
    let second = Arc::new(HookLogger::plain("second", &order));
    let mut fixture = Fixture::new();
    add(&mut fixture, &first);
    add(&mut fixture, &second);
    run(path, &fixture).await;
    assert_eq!(
        trail(&order),
        [
            "first.hook",
            "second.hook",
            "first.success",
            "second.success"
        ]
    );
    assert_eq!(
        second.seen_kwargs(0).get("first_hooked"),
        Some(&Json::Bool(true))
    );
    let Json::Object(result) = second.seen_result(0) else {
        panic!("the result reaches the second hook as an object");
    };
    assert_eq!(
        result.get("hooked_by"),
        Some(&Json::Text("first".to_owned()))
    );
}

#[tokio::test]
async fn logging_hook_edits_reach_the_success_call() {
    let order = Trail::default();
    let first = Arc::new(HookLogger::plain("first", &order));
    let mut fixture = Fixture::new();
    add(&mut fixture, &first);
    run("async", &fixture).await;
    let call = first.delivered_call();
    assert_eq!(
        call.call_details.get("first_hooked"),
        Some(&Json::Bool(true))
    );
    let Json::Object(response) = &call.response else {
        panic!("the delivered response is an object");
    };
    assert_eq!(
        response.get("hooked_by"),
        Some(&Json::Text("first".to_owned()))
    );
}

#[tokio::test]
async fn logging_hook_redacts_for_a_logger_with_message_logging_off() {
    let order = Trail::default();
    let before = Arc::new(HookLogger::plain("before", &order));
    let mut quiet_logger = HookLogger::plain("quiet", &order);
    quiet_logger.message_logging = false;
    let quiet = Arc::new(quiet_logger);
    let after = Arc::new(HookLogger::plain("after", &order));
    let mut fixture = Fixture::new();
    add(&mut fixture, &before);
    add(&mut fixture, &quiet);
    add(&mut fixture, &after);
    run("async", &fixture).await;
    assert_eq!(before.seen_kwargs(0).get("messages"), Some(&parse(PROMPT)));
    assert_eq!(
        quiet.seen_kwargs(0).get("messages"),
        Some(&redacted_messages_json())
    );
    assert_eq!(quiet.seen_result(0), hooked(REDACTED_ANSWER, "before"));
    assert_eq!(
        after.delivered_call().response,
        hooked(REDACTED_ANSWER, "after")
    );
}

#[tokio::test]
async fn logging_hook_skips_redaction_for_a_guardrail_and_drops_the_snapshot() {
    let order = Trail::default();
    let mut guard_logger = HookLogger::plain("guard", &order);
    guard_logger.gate = Some(true);
    guard_logger.message_logging = false;
    let guardrail = Arc::new(guard_logger);
    let mut fixture = Fixture::new();
    add(&mut fixture, &guardrail);
    run("async", &fixture).await;
    assert_eq!(guardrail.seen_result(0), parse(ANSWER));
    assert_eq!(
        guardrail.seen_kwargs(0).get("messages"),
        Some(&parse(PROMPT))
    );
    assert!(!guardrail.delivered_snapshot());
}

#[rstest]
#[case::sync("sync")]
#[case::async_path("async")]
#[tokio::test]
async fn logging_hook_skips_a_guardrail_whose_gate_is_not_true(#[case] path: &str) {
    let order = Trail::default();
    let mut guard_logger = HookLogger::plain("guard", &order);
    guard_logger.gate = Some(false);
    let guardrail = Arc::new(guard_logger);
    let mut fixture = Fixture::new();
    add(&mut fixture, &guardrail);
    run(path, &fixture).await;
    assert_eq!(trail(&order), ["guard.success"]);
    assert!(guardrail.delivered_snapshot());
}

#[tokio::test]
async fn logging_hook_survives_a_failing_async_hook() {
    let counted = Arc::new(RecordingCounter::default());
    let mut counting = FakeLogger::new("prometheus", &Arc::new(CallLog::default()));
    counting.counter = Some(Arc::clone(&counted));
    let order = Trail::default();
    let mut failing_logger = HookLogger::plain("failing", &order);
    failing_logger.fail = true;
    let failing = Arc::new(failing_logger);
    let second = Arc::new(HookLogger::plain("second", &order));
    let mut fixture = Fixture::new();
    fixture.add(&Arc::new(counting));
    add(&mut fixture, &failing);
    add(&mut fixture, &second);
    run("async", &fixture).await;
    assert_eq!(
        trail(&order),
        [
            "failing.hook",
            "second.hook",
            "failing.success",
            "second.success"
        ]
    );
    assert_eq!(counted.calls(), ["failing"]);
}

#[tokio::test]
async fn logging_hook_error_ends_the_sync_handler() {
    let order = Trail::default();
    let mut failing_logger = HookLogger::plain("failing", &order);
    failing_logger.fail = true;
    let failing = Arc::new(failing_logger);
    let second = Arc::new(HookLogger::plain("second", &order));
    let mut fixture = Fixture::new();
    add(&mut fixture, &failing);
    add(&mut fixture, &second);
    run("sync", &fixture).await;
    assert_eq!(trail(&order), ["failing.hook"]);
}
