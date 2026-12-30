#![cfg(test)]

use std::collections::BTreeMap;
use std::future::pending;
use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::UNIX_EPOCH;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::base::UnreachableFallback;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_core::api::decisions_send::format::DecisionsOutput;
use betterlite_models::decisions::openai::{DecisionAnswer, DecisionQuestion, DecisionResponse};
use betterlite_models::judge_primitives::target::JudgeVia;
use futures_util::FutureExt as _;
use rstest::rstest;
use tokio::runtime::Builder;
use tracing::subscriber::set_default;
use tracing_subscriber::fmt;

use super::DecisionModelGuardrail;
use super::call::{DecisionCall, Decisions, Route};
use super::init::DecisionModelArgs;
use super::text::{chunks, screen_texts};
use super::verdict::Scores;
use crate::generic_guardrail_contracts::GuardrailInputType;
use crate::guardrail_base::contract::GuardrailContract as _;
use crate::guardrail_base::failure::GuardrailFailure;
use crate::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use crate::guardrail_records::error::GuardrailSpanError;
use crate::guardrail_records::record::{
    GuardrailInvocationRecord, GuardrailSpanSink, GuardrailStatus,
};
use crate::unified_dispatch::flags::{STREAMING_END_OF_STREAM_ONLY, STREAMING_SAMPLING_RATE};

#[test]
fn texts_and_unique_assistant_calls() {
    let inputs: GuardrailApiInputs = serde_json::from_str(r#"{
        "texts":["  "," plain ","plain","plain","f(a)",""],
        "tool_calls":[{},{"function":{}},{"function":{"arguments":3}},{"function":{"arguments":" "}},
        {"function":{"name":"f","arguments":"a"}},{"function":{"arguments":" b "}}],
        "structured_messages":[
          {"role":"user","tool_calls":[{"function":{"name":"ignored","arguments":"c"}}]},
          {"role":"assistant","tool_calls":[{"function":{"name":"f","arguments":"a"}},{"function":{"name":"g","arguments":"a"}}]},
          {"role":"assistant","tool_calls":[{"function":{"name":"h","arguments":"d"}}]}
        ]
    }"#).unwrap();
    assert_eq!(
        screen_texts(&inputs),
        [
            " plain ", "plain", "plain", "f(a)", "f(a)", "( b )", "g(a)", "h(d)"
        ]
    );
}

#[rstest]
#[case::short("abc",4,&["abc"])]
#[case::exact("abcd",4,&["abcd"])]
#[case::one_more("abcde",4,&["abcd","de"])]
#[case::exact_steps("abcdefghij",4,&["abcd","defg","ghij"])]
#[case::unicode("\u{1f600}\u{e9}abcdefg",4,&["\u{1f600}\u{e9}ab","bcde","efg"])]
#[case::floor("abcdefghij",7,&["abcdefg","ghij"])]
#[case::no_overlap("abcde",3,&["abc","de"])]
#[case::one("ab",1,&["a","b"])]
fn overlapping_chunks(#[case] text: &str, #[case] limit: usize, #[case] expected: &[&str]) {
    let parts: Vec<_> = chunks(text, NonZeroUsize::new(limit).unwrap()).collect();
    assert_eq!(parts, expected);
}

#[test]
fn overlap_is_capped() {
    let text = "\u{e9}".repeat(8005);
    let parts: Vec<_> = chunks(&text, NonZeroUsize::new(8004).unwrap()).collect();
    assert_eq!(parts, ["\u{e9}".repeat(8004), "\u{e9}".repeat(2001)]);
}

fn args() -> DecisionModelArgs {
    let checks = serde_json::from_str(r#"[{"name":"risk","instructions":"review"},{"name":"note","instructions":"observe","action":"log"}]"#).unwrap();
    DecisionModelArgs::new("screen", "judge", checks).unwrap()
}

fn answers(text: &str) -> Vec<DecisionAnswer> {
    let body = format!(
        r#"[{{"type":"predicate","name":"risk","probability":{text}}},{{"type":"predicate","name":"note","probability":0.8}}]"#
    );
    serde_json::from_str(&body).unwrap()
}

#[test]
fn maximum_includes_threshold() {
    let config = args();
    let mut scores = Scores::new(&config.checks);
    scores.add(&answers("0.69"));
    let first = scores.verdicts(&config);
    assert!(!first[0].flagged);
    assert!(first[1].flagged);
    scores.add(&answers("0.7"));
    scores.add(&answers("0.1"));
    let verdicts = scores.verdicts(&config);
    assert_eq!(
        serde_json::to_string(&verdicts).unwrap(),
        concat!(
            r#"[{"name":"risk","probability":0.7,"threshold":0.7,"action":"block","flagged":true,"reason":null},"#,
            r#"{"name":"note","probability":0.8,"threshold":0.7,"action":"log","flagged":true,"reason":null}]"#
        )
    );
}

#[test]
fn missing_and_duplicate_answers() {
    let mut config = args();
    let mut scores = Scores::new(&config.checks);
    scores.add(&answers("0.3"));
    let partial: Vec<DecisionAnswer> = serde_json::from_str(
        r#"[
        {"type":"predicate","name":"risk","probability":0.99},
        {"type":"refusal","name":"risk"},
        {"type":"predicate","probability":1}
    ]"#,
    )
    .unwrap();
    scores.add(&partial);
    let closed = scores.verdicts(&config);
    assert_eq!(closed[0].probability, Some(0.3_f64));
    assert_eq!(closed[0].reason, Some("no_answer"));
    assert!(closed[0].flagged);
    assert!(closed[1].flagged);
    config.unreachable_fallback = UnreachableFallback::FailOpen;
    assert!(!scores.verdicts(&config)[0].flagged);
    let mut missing = Scores::new(&config.checks);
    missing.add(&[]);
    config.unreachable_fallback = UnreachableFallback::FailClosed;
    let absent = missing.verdicts(&config);
    assert_eq!(absent[0].probability, None);
    assert!(absent[0].flagged);
    assert_eq!(absent[1].reason, Some("no_answer"));
    assert!(!absent[1].flagged);
}

#[derive(Default)]
struct Trace {
    texts: Mutex<Vec<String>>,
    records: Mutex<Vec<GuardrailInvocationRecord>>,
}

impl GuardrailSpanSink for Trace {
    fn emit(&self, record: &GuardrailInvocationRecord) -> Result<(), GuardrailSpanError> {
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(record.clone());
        Ok(())
    }
}

struct Mock {
    via: JudgeVia,
    trace: Arc<Trace>,
}

impl Decisions for Mock {
    type Error = io::Error;

    fn judge_target(&self, model: &str) -> JudgeVia {
        assert_eq!(model, "judge");
        self.via
    }

    async fn decide(&self, call: DecisionCall<'_>) -> Result<DecisionsOutput, Self::Error> {
        assert_eq!(call.model, "judge");
        assert_eq!(call.timeout, Some(2.5_f64));
        assert_eq!(call.num_retries, 0);
        let expected = match self.via {
            JudgeVia::Router => Route::Router { fallbacks: [] },
            JudgeVia::Sdk | JudgeVia::Nothing => Route::Sdk,
        };
        assert_eq!(call.route, expected);
        assert_questions(call.questions);
        self.trace.texts.lock().unwrap().push(call.input.to_owned());
        if call.input == "fail" {
            return Err(io::Error::other("upstream detail"));
        }
        if call.input == "bad" {
            return Ok(DecisionsOutput::SystemOne(
                serde_json::from_str(r#"{"answers":{}}"#).unwrap(),
            ));
        }
        if call.input.starts_with('z') {
            return pending().await;
        }
        let mut response: DecisionResponse = serde_json::from_str(r#"{"model":"judge","answers":[],"usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}}"#).unwrap();
        response.answers = answers(if call.input == "deny" { "0.7" } else { "0.2" });
        if call.input == "safe" {
            response.answers = serde_json::from_str(r#"[{"type":"predicate","name":"risk","probability":0},{"type":"predicate","name":"note","probability":0}]"#).unwrap();
        }
        Ok(DecisionsOutput::OpenAi(response))
    }
}

fn guard(
    via: JudgeVia,
    fallback: UnreachableFallback,
) -> (DecisionModelGuardrail<Mock>, Arc<Trace>) {
    let mut config = args();
    config.unreachable_fallback = fallback;
    config.timeout = Some(2.5_f64);
    config.max_concurrent_decision_calls = NonZeroUsize::new(2).unwrap();
    config.max_input_chars = NonZeroUsize::new(4).unwrap();
    let trace = Arc::new(Trace::default());
    let calls = Mock {
        via,
        trace: Arc::clone(&trace),
    };
    let guardrail =
        DecisionModelGuardrail::new(config, calls, || UNIX_EPOCH, Arc::clone(&trace)).unwrap();
    (guardrail, trace)
}

fn inputs(texts: &[&str]) -> GuardrailApiInputs {
    GuardrailApiInputs {
        texts: Some(texts.iter().map(|text| (*text).to_owned()).collect()),
        images: None,
        tools: None,
        tool_calls: None,
        structured_messages: None,
        model: Some("original".to_owned()),
        stream_holdback_chars: None,
    }
}

#[test]
fn streaming_attributes_defaults() {
    let (guardrail, _) = guard(JudgeVia::Sdk, UnreachableFallback::FailClosed);
    assert_eq!(
        guardrail.streaming_attributes(),
        BTreeMap::from([
            (
                STREAMING_END_OF_STREAM_ONLY.to_owned(),
                GuardrailValue::Boolean(false),
            ),
            (
                STREAMING_SAMPLING_RATE.to_owned(),
                GuardrailValue::UnsignedInteger(5),
            ),
        ])
    );
}

#[test]
fn streaming_attributes_configured() {
    let mut config = args();
    config.streaming_end_of_stream_only = true;
    config.streaming_sampling_rate = 2;
    let trace = Arc::new(Trace::default());
    let calls = Mock {
        via: JudgeVia::Sdk,
        trace: Arc::clone(&trace),
    };
    let guardrail = DecisionModelGuardrail::new(config, calls, || UNIX_EPOCH, trace).unwrap();
    assert_eq!(
        guardrail.streaming_attributes(),
        BTreeMap::from([
            (
                STREAMING_END_OF_STREAM_ONLY.to_owned(),
                GuardrailValue::Boolean(true),
            ),
            (
                STREAMING_SAMPLING_RATE.to_owned(),
                GuardrailValue::UnsignedInteger(2),
            ),
        ])
    );
}

#[tokio::test]
async fn metadata_and_empty_input() {
    let (guardrail, trace) = guard(JudgeVia::Sdk, UnreachableFallback::FailClosed);
    assert_eq!(
        guardrail.get_supported_event_hooks().unwrap(),
        [
            GuardrailEventHooks::PreCall,
            GuardrailEventHooks::DuringCall,
            GuardrailEventHooks::PostCall
        ]
    );
    assert_eq!(
        serde_json::to_string(&guardrail.get_config_model()).unwrap(),
        r#"{"model":"DecisionModelGuardrailConfigModel","ui_friendly_name":"Decision Model"}"#
    );
    assert!(guardrail.base.settings.switches.records_own_information);
    assert!(
        guardrail
            .base
            .settings
            .switches
            .uses_apply_guardrail_interface
    );
    assert_eq!(guardrail.streaming_settings(), (false, 5));
    let mut data = BTreeMap::new();
    let empty = inputs(&[" ", ""]);
    let result = guardrail
        .apply_guardrail(empty.clone(), &mut data, GuardrailInputType::Request, None)
        .await
        .unwrap();
    assert_eq!(empty, result);
    assert!(data.is_empty());
    assert!(trace.texts.lock().unwrap().is_empty());
    assert!(trace.records.lock().unwrap().is_empty());
}

#[tokio::test]
async fn block_wins_over_failed_chunk() {
    let (guardrail, trace) = guard(JudgeVia::Router, UnreachableFallback::FailOpen);
    let mut data = BTreeMap::new();
    let mut log = GuardrailLogTarget {
        litellm_params: Some(BTreeMap::new()),
        model_call_params: None,
    };
    let error = guardrail
        .apply_guardrail(
            inputs(&["okay", "fail", "denyabc", "skip"]),
            &mut data,
            GuardrailInputType::Response,
            Some(&mut log),
        )
        .await
        .unwrap_err();
    let GuardrailFailure::HttpObject { status, detail } = error else {
        panic!("expected a block")
    };
    assert_eq!(status, 400);
    assert_eq!(
        serde_json::to_string(&detail).unwrap(),
        r#"{"error":"Violated decision model guardrail policy","guardrail_name":"screen","flagged_checks":["risk"]}"#
    );
    assert_eq!(
        *trace.texts.lock().unwrap(),
        ["okay", "fail", "deny", "yabc"]
    );
    assert_eq!(log.litellm_params.unwrap(), data);
    assert_block_record(&trace.records.lock().unwrap());
}

fn assert_block_record(records: &[GuardrailInvocationRecord]) {
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(
        record.guardrail_status,
        GuardrailStatus::GuardrailIntervened
    );
    assert_eq!(record.guardrail_provider.as_deref(), Some("decision_model"));
    assert_eq!(record.guardrail_name.as_deref(), Some("screen"));
    assert_eq!(record.start_time, Some(0.0_f64));
    assert_eq!(record.end_time, Some(0.0_f64));
}

#[rstest]
#[case::wrong_format(&["bad"], UnreachableFallback::FailClosed, 0, false)]
#[case::error(&["fail"], UnreachableFallback::FailOpen, 0, true)]
#[case::partial_closed(&["fail","okay"], UnreachableFallback::FailClosed, 2, false)]
#[case::partial_open(&["okay","fail"], UnreachableFallback::FailOpen, 2, true)]
#[tokio::test]
async fn failure_policy(
    #[case] texts: &[&str],
    #[case] fallback: UnreachableFallback,
    #[case] checks: usize,
    #[case] allowed: bool,
) {
    let (guardrail, trace) = guard(JudgeVia::Nothing, fallback);
    let mut data = BTreeMap::new();
    let result = guardrail
        .apply_guardrail(inputs(texts), &mut data, GuardrailInputType::Request, None)
        .await;
    if allowed {
        assert_eq!(result.unwrap(), inputs(texts));
    } else {
        let GuardrailFailure::HttpObject { status, detail } = result.unwrap_err() else {
            panic!("expected failure")
        };
        assert_eq!(status, 502);
        assert_eq!(
            serde_json::to_string(&detail).unwrap(),
            r#"{"error":"Decision model guardrail failed to respond"}"#
        );
    }
    let records = trace.records.lock().unwrap().clone();
    assert_eq!(records.len(), 1);
    assert_eq!(
        records[0].guardrail_status,
        GuardrailStatus::GuardrailFailedToRespond
    );
    let GuardrailValue::Object(response) = &records[0].guardrail_response else {
        panic!("missing response")
    };
    assert_eq!(response["model"], GuardrailValue::Text("judge".to_owned()));
    let GuardrailValue::Array(items) = &response["checks"] else {
        panic!("missing checks")
    };
    assert_eq!(items.len(), checks);
}

#[tokio::test]
async fn shared_limit_and_cancellation() {
    let (guardrail, trace) = guard(JudgeVia::Sdk, UnreachableFallback::FailClosed);
    let mut data = BTreeMap::new();
    let mut other = BTreeMap::new();
    let mut first = Box::pin(guardrail.apply_guardrail(
        inputs(&["zzzzzzzz"]),
        &mut data,
        GuardrailInputType::Request,
        None,
    ));
    assert!(first.as_mut().now_or_never().is_none());
    let mut second = Box::pin(guardrail.apply_guardrail(
        inputs(&["okay"]),
        &mut other,
        GuardrailInputType::Request,
        None,
    ));
    assert!(second.as_mut().now_or_never().is_none());
    assert_eq!(*trace.texts.lock().unwrap(), ["zzzz", "zzzz"]);
    let (independent, _) = guard(JudgeVia::Sdk, UnreachableFallback::FailClosed);
    assert_eq!(
        independent
            .caller
            .semaphore(independent.args.max_concurrent_decision_calls)
            .await
            .unwrap()
            .available_permits(),
        2
    );
    drop(first);
    assert!(data.is_empty());
    second.await.unwrap();
    let records = trace.records.lock().unwrap().clone();
    assert_eq!(records.len(), 1);
    assert_eq!(
        records[0].guardrail_status,
        GuardrailStatus::GuardrailFlagged
    );
}

#[test]
fn runtime_local_limits() {
    let (guardrail, _) = guard(JudgeVia::Sdk, UnreachableFallback::FailClosed);
    let first = Builder::new_current_thread().build().unwrap();
    let second = Builder::new_current_thread().build().unwrap();
    let size = guardrail.args.max_concurrent_decision_calls;
    let left = first.block_on(guardrail.caller.semaphore(size)).unwrap();
    let right = second.block_on(guardrail.caller.semaphore(size)).unwrap();
    assert!(!Arc::ptr_eq(&left, &right));
    assert_eq!(left.available_permits(), 2);
    assert_eq!(guardrail.caller.limits.blocking_lock().len(), 2);
    assert!(Arc::ptr_eq(
        &first.block_on(guardrail.caller.semaphore(size)).unwrap(),
        &left
    ));
}

fn assert_questions(questions: &[DecisionQuestion]) {
    assert_eq!(
        serde_json::to_string(questions).unwrap(),
        concat!(
            r#"[{"type":"predicate","name":"risk","instructions":"review"},"#,
            r#"{"type":"predicate","name":"note","instructions":"observe"}]"#
        )
    );
}

#[tokio::test]
async fn successful_response() {
    let (guardrail, trace) = guard(JudgeVia::Sdk, UnreachableFallback::FailClosed);
    let mut data = BTreeMap::new();
    let original = inputs(&["safe"]);
    let passed = guardrail
        .apply_guardrail(
            original.clone(),
            &mut data,
            GuardrailInputType::Response,
            None,
        )
        .await
        .unwrap();
    assert_eq!(passed, original);
    let records = trace.records.lock().unwrap().clone();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].guardrail_status, GuardrailStatus::Success);
    assert_eq!(
        serde_json::to_string(&records[0].guardrail_response).unwrap(),
        concat!(
            r#"{"checks":[{"action":"block","flagged":false,"name":"risk","probability":0.0,"threshold":0.7},"#,
            r#"{"action":"log","flagged":false,"name":"note","probability":0.0,"threshold":0.7}],"model":"judge"}"#
        )
    );
}

#[derive(Default, Clone)]
struct Warnings(Arc<Mutex<Vec<u8>>>);

impl Write for Warnings {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn warning_counts_missing_calls() {
    let output = Warnings::default();
    let writer = output.clone();
    let subscriber = fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .finish();
    let listener = set_default(subscriber);
    let mut config = args();
    config.unreachable_fallback = UnreachableFallback::FailOpen;
    let mut scores = Scores::new(&config.checks);
    scores.add(&answers("0.8"));
    scores.add(&[]);
    let checks = scores.verdicts(&config);
    drop(listener);
    assert!(checks[0].flagged);
    assert_eq!(checks[0].reason, Some("no_answer"));
    let logs = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
    assert!(logs.contains("decision_model guardrail screen: check 'risk' got no predicate answer in 1 of 2 decisions calls"),"{logs}");
}
