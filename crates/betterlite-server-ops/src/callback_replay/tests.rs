#![cfg(test)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::logging_privacy::Settings as PrivacySettings;
use betterlite_error::normalize::Normalizer;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::exporter_options::failure_counter::CallbackFailureCounter;
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_logging::logging_failure::blocking_executor::BlockingFailureExecutor;
use betterlite_logging::logging_metadata::base64::Base64Truncator;
use betterlite_logging::logging_service_events::clock::SystemClock;
use betterlite_logging::logging_state::types::Messages;
use betterlite_logging::logging_streams::assembler::ChatStreamAssembler;
use betterlite_logging::payload::builder::{PayloadBuilder, PayloadBuilderConfig};
use betterlite_logging::payload::deps::{PayloadSettings, PayloadSources};
use betterlite_logging::payload::emit::{EmitError, PayloadEmitter};
use betterlite_logging::payload::lifecycle::{LoggingLifecycle, LoggingLifecycleConfig};
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::Registration;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_models::decisions::Json;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;
use serde_json::Number;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use super::records::{
    CallbackLogRecord, CallbackLogStatus, CallbackLogsError, MAX_CALLBACK_LOG_RECORDS,
    decode_callback_logs,
};
use super::replay::{
    DEFAULT_CALL_TYPE, REPLAYED_FAILURE, ReplayOutcome, ReplayPlan, ReplayTime, ReplayTimeError,
    epoch_to_datetime, plan_replay, replay_time, resolve_time,
};
use super::replayer::{
    CallbackLogFailure, CallbackLogsResponse, CallbackReplayer, ReplayError, ReplayTarget,
    replay_batch,
};

const MINIMAL_RECORD: &str = r#"{"status":"success","standard_logging_payload":{},"extra":true}"#;

fn decoded(json: &str) -> Vec<CallbackLogRecord> {
    decode_callback_logs(json.as_bytes()).unwrap()
}

fn only_record(json: &str) -> CallbackLogRecord {
    let mut records = decoded(json);
    assert_eq!(records.len(), 1);
    records.remove(0)
}

fn record_batch(records: &[(&str, &str)]) -> String {
    let items: Vec<String> = records
        .iter()
        .map(|(status, payload)| {
            format!(r#"{{"status":"{status}","standard_logging_payload":{payload}}}"#)
        })
        .collect();
    format!(r#"{{"records":[{}]}}"#, items.join(","))
}

fn one_record(status: &str, payload: &str) -> String {
    record_batch(&[(status, payload)])
}

fn empty_object() -> IndexMap<String, Json> {
    IndexMap::new()
}

fn at(seconds: i64) -> DateTime<FixedOffset> {
    DateTime::from_timestamp(seconds, 0).unwrap().fixed_offset()
}

fn counting_clock(start: i64) -> impl FnMut() -> DateTime<FixedOffset> {
    let mut next = start;
    move || {
        next += 1;
        at(next)
    }
}

#[test]
fn decodes_a_minimal_batch_and_ignores_extra_fields() {
    let record = only_record(MINIMAL_RECORD);
    assert_eq!(record.status, CallbackLogStatus::Success);
    assert_eq!(record.standard_logging_payload, empty_object());
    assert_eq!(record.error, None);
}

#[test]
fn accepts_an_empty_records_list() {
    assert_eq!(decoded(r#"{"records":[]}"#), Vec::new());
}

#[test]
fn accepts_exactly_the_record_cap() {
    let item = r#"{"status":"success","standard_logging_payload":{}}"#;
    let records = vec![item; MAX_CALLBACK_LOG_RECORDS];
    let body = format!(r#"{{"records":[{}]}}"#, records.join(","));
    assert_eq!(decoded(&body).len(), MAX_CALLBACK_LOG_RECORDS);
}

#[test]
fn rejects_a_batch_one_record_over_the_cap() {
    let item = r#"{"status":"success","standard_logging_payload":{}}"#;
    let records = vec![item; MAX_CALLBACK_LOG_RECORDS + 1];
    let body = format!(r#"{{"records":[{}]}}"#, records.join(","));
    assert_eq!(
        decode_callback_logs(body.as_bytes()).unwrap_err(),
        CallbackLogsError::TooMany {
            count: MAX_CALLBACK_LOG_RECORDS + 1,
        }
    );
}

#[test]
fn rejects_a_body_that_is_not_an_object() {
    assert_eq!(
        decode_callback_logs(b"[]").unwrap_err(),
        CallbackLogsError::RootShape
    );
    assert_eq!(
        decode_callback_logs(b"not json").unwrap_err(),
        CallbackLogsError::Json
    );
}

#[test]
fn rejects_a_missing_or_misshapen_records_field() {
    assert_eq!(
        decode_callback_logs(b"{}").unwrap_err(),
        CallbackLogsError::MissingRecords
    );
    assert_eq!(
        decode_callback_logs(br#"{"records":{}}"#).unwrap_err(),
        CallbackLogsError::RecordsShape
    );
}

#[test]
fn rejects_a_record_that_is_not_an_object() {
    assert_eq!(
        decode_callback_logs(br#"{"records":[7]}"#).unwrap_err(),
        CallbackLogsError::RecordShape { index: 0 }
    );
    let error = CallbackLogsError::RecordShape { index: 2 };
    assert_eq!(error.kind(), "dict_type");
    assert_eq!(error.to_string(), "record 2 is not a JSON object");
}

#[test]
fn rejects_an_unknown_or_missing_status() {
    assert_eq!(
        decode_callback_logs(br#"{"records":[{"standard_logging_payload":{}}]}"#).unwrap_err(),
        CallbackLogsError::Field {
            kind: "missing",
            message: "record 0: status Field required".to_owned(),
        }
    );
    assert_eq!(
        decode_callback_logs(br#"{"records":[{"status":"weird","standard_logging_payload":{}}]}"#)
            .unwrap_err(),
        CallbackLogsError::Field {
            kind: "literal_error",
            message: "record 0: status Input should be 'success' or 'failure'".to_owned(),
        }
    );
}

#[test]
fn rejects_a_missing_or_misshapen_payload() {
    assert_eq!(
        decode_callback_logs(br#"{"records":[{"status":"failure"}]}"#).unwrap_err(),
        CallbackLogsError::Field {
            kind: "missing",
            message: "record 0: standard_logging_payload Field required".to_owned(),
        }
    );
    assert_eq!(
        decode_callback_logs(
            br#"{"records":[{"status":"failure","standard_logging_payload":[]}]}"#
        )
        .unwrap_err(),
        CallbackLogsError::Field {
            kind: "dict_type",
            message:
                "record 0: standard_logging_payload Input should be a valid dictionary or object"
                    .to_owned(),
        }
    );
}

#[test]
fn accepts_a_null_error_and_rejects_other_shapes() {
    let null = only_record(
        r#"{"records":[{"status":"failure","standard_logging_payload":{},"error":null}]}"#,
    );
    assert_eq!(null.error, None);
    let text = only_record(
        r#"{"records":[{"status":"failure","standard_logging_payload":{},"error":""}]}"#,
    );
    assert_eq!(text.error, Some(String::new()));
    assert_eq!(
        decode_callback_logs(
            br#"{"records":[{"status":"failure","standard_logging_payload":{},"error":5}]}"#
        )
        .unwrap_err(),
        CallbackLogsError::Field {
            kind: "string_type",
            message: "record 0: error Input should be a valid string".to_owned(),
        }
    );
}

#[test]
fn turns_epoch_seconds_into_utc() {
    assert_eq!(epoch_to_datetime(0.0).unwrap(), at(0));
    let fraction = epoch_to_datetime(1.5).unwrap();
    assert_eq!(fraction.timestamp(), 1);
    assert_eq!(fraction.timestamp_subsec_nanos(), 500_000_000);
    let negative = epoch_to_datetime(-0.5).unwrap();
    assert_eq!(negative.timestamp(), -1);
    assert_eq!(negative.timestamp_subsec_nanos(), 500_000_000);
    assert_eq!(
        epoch_to_datetime(-62_135_596_800.0).unwrap(),
        at(-62_135_596_800)
    );
}

#[test]
fn reports_cpython_timestamp_errors() {
    assert_eq!(
        epoch_to_datetime(f64::NAN).unwrap_err(),
        ReplayTimeError::NotANumber
    );
    assert_eq!(
        epoch_to_datetime(f64::INFINITY).unwrap_err(),
        ReplayTimeError::Timestamp
    );
    assert_eq!(
        epoch_to_datetime(1e300).unwrap_err(),
        ReplayTimeError::Timestamp
    );
    assert_eq!(
        epoch_to_datetime(253_402_300_800.0).unwrap_err(),
        ReplayTimeError::Year { year: 10_000 }
    );
    assert_eq!(
        epoch_to_datetime(-62_135_596_801.0).unwrap_err(),
        ReplayTimeError::Year { year: 0 }
    );
    assert_eq!(
        ReplayTimeError::Year { year: 10_000 }.to_string(),
        "year 10000 is out of range"
    );
}

#[test]
fn reads_numbers_as_epoch_seconds_and_everything_else_as_other() {
    let number = Json::Number(Number::from_f64(1.5).unwrap());
    assert_eq!(replay_time(Some(&number)), ReplayTime::Seconds(1.5));
    assert_eq!(
        replay_time(Some(&Json::Text("2024-01-01T00:00:00Z".to_owned()))),
        ReplayTime::Other
    );
    assert_eq!(replay_time(Some(&Json::Bool(true))), ReplayTime::Other);
    assert_eq!(replay_time(Some(&Json::Null)), ReplayTime::Other);
    assert_eq!(replay_time(None), ReplayTime::Other);
}

#[test]
fn typed_datetimes_are_kept_and_other_values_read_the_clock() {
    let typed = at(123);
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&calls);
    let mut clock = {
        let mut clock = counting_clock(500);
        move || {
            counted.fetch_add(1, Ordering::Relaxed);
            clock()
        }
    };
    let resolved = resolve_time(&ReplayTime::Typed(typed.clone()), &mut clock).unwrap();
    assert_eq!(resolved, typed);
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    let from_clock = resolve_time(&ReplayTime::Other, &mut clock).unwrap();
    assert_eq!(from_clock, at(501));
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    let epoch = resolve_time(&ReplayTime::Seconds(7.0), &mut clock).unwrap();
    assert_eq!(epoch, at(7));
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}

#[test]
fn defaults_the_model_call_type_and_call_id() {
    let record = only_record(&one_record("success", "{}"));
    let mut clock = counting_clock(0);
    let plan = plan_replay(&record, &mut clock).unwrap();
    assert_eq!(plan.init.model, "");
    assert_eq!(plan.init.call_type, DEFAULT_CALL_TYPE);
    assert_eq!(plan.init.stream, Some(false));
    assert_eq!(plan.init.function_id, "");
    assert_eq!(plan.init.messages, Some(Messages::Values(Vec::new())));
    assert!(Uuid::parse_str(&plan.init.litellm_call_id).is_ok());
}

#[test]
fn keeps_the_payload_model_call_type_and_messages() {
    let payload = r#"{"model":"gpt-4o","call_type":"completion","messages":[{"role":"user","content":"hi"}]}"#;
    let record = only_record(&one_record("success", payload));
    let mut clock = counting_clock(0);
    let plan = plan_replay(&record, &mut clock).unwrap();
    assert_eq!(plan.init.model, "gpt-4o");
    assert_eq!(plan.init.call_type, "completion");
    assert_eq!(
        plan.init.messages,
        Some(Messages::Values(vec![Json::Object(IndexMap::from([
            ("role".to_owned(), Json::Text("user".to_owned())),
            ("content".to_owned(), Json::Text("hi".to_owned())),
        ]))]))
    );
}

#[test]
fn an_empty_call_type_falls_back_to_acompletion() {
    let record = only_record(&one_record("success", r#"{"call_type":""}"#));
    let mut clock = counting_clock(0);
    let plan = plan_replay(&record, &mut clock).unwrap();
    assert_eq!(plan.init.call_type, DEFAULT_CALL_TYPE);
}

#[test]
fn prefers_litellm_call_id_then_id_then_a_fresh_uuid() {
    let with_both = only_record(&one_record(
        "success",
        r#"{"litellm_call_id":"preferred","id":"fallback"}"#,
    ));
    let mut clock = counting_clock(0);
    let plan = plan_replay(&with_both, &mut clock).unwrap();
    assert_eq!(plan.init.litellm_call_id, "preferred");
    let with_id = only_record(&one_record(
        "success",
        r#"{"litellm_call_id":"","id":"fallback"}"#,
    ));
    let first = plan_replay(&with_id, &mut clock)
        .unwrap()
        .init
        .litellm_call_id;
    let second = plan_replay(&with_id, &mut clock)
        .unwrap()
        .init
        .litellm_call_id;
    assert_eq!(first, "fallback");
    assert_eq!(second, "fallback");
    let without_ids = only_record(&one_record("success", "{}"));
    let generated = plan_replay(&without_ids, &mut clock)
        .unwrap()
        .init
        .litellm_call_id;
    assert!(Uuid::parse_str(&generated).is_ok());
}

#[test]
fn reads_the_clock_separately_for_each_conversion() {
    let record = only_record(&one_record("success", "{}"));
    let mut clock = counting_clock(0);
    let plan = plan_replay(&record, &mut clock).unwrap();
    assert_eq!(plan.init.start_time, at(1));
    assert_eq!(plan.start_time, at(2));
    assert_eq!(plan.end_time, at(3));
}

#[test]
fn numeric_start_and_end_times_keep_their_values() {
    let record = only_record(&one_record(
        "success",
        r#"{"startTime":100.0,"endTime":200.0}"#,
    ));
    let mut clock = counting_clock(0);
    let plan = plan_replay(&record, &mut clock).unwrap();
    assert_eq!(plan.init.start_time, at(100));
    assert_eq!(plan.start_time, at(100));
    assert_eq!(plan.end_time, at(200));
}

#[test]
fn an_unrepresentable_start_time_fails_the_plan() {
    let record = only_record(&one_record("success", r#"{"startTime":253402300800}"#));
    let mut clock = counting_clock(0);
    let Err(error) = plan_replay(&record, &mut clock) else {
        panic!("the start time must be out of range");
    };
    assert_eq!(error, ReplayTimeError::Year { year: 10_000 });
    assert_eq!(error.to_string(), "year 10000 is out of range");
}

#[test]
fn seeds_the_details_callbacks_read() {
    let payload = r#"{"model":"gpt-4o","call_type":"completion","custom_llm_provider":"openai","response_cost":0.25,"cache_hit":true}"#;
    let record = only_record(&one_record("success", payload));
    let mut clock = counting_clock(0);
    let plan = plan_replay(&record, &mut clock).unwrap();
    assert_eq!(
        plan.details.get("model"),
        Some(&Json::Text("gpt-4o".to_owned()))
    );
    assert_eq!(
        plan.details.get("call_type"),
        Some(&Json::Text("completion".to_owned()))
    );
    assert_eq!(
        plan.details.get("custom_llm_provider"),
        Some(&Json::Text("openai".to_owned()))
    );
    assert_eq!(
        plan.details.get("response_cost"),
        Some(&Json::Number(Number::from_f64(0.25).unwrap()))
    );
    assert_eq!(plan.details.get("cache_hit"), Some(&Json::Bool(true)));
    let expected_payload = serde_json::from_str::<Json>(payload).unwrap();
    assert_eq!(
        plan.details.get("standard_logging_object"),
        Some(&expected_payload)
    );
}

#[test]
fn a_missing_or_zero_cost_and_cache_hit_take_their_defaults() {
    let absent = only_record(&one_record("success", "{}"));
    let mut clock = counting_clock(0);
    let plan = plan_replay(&absent, &mut clock).unwrap();
    assert_eq!(
        plan.details.get("response_cost"),
        Some(&Json::Number(Number::from_f64(0.0).unwrap()))
    );
    assert_eq!(plan.details.get("cache_hit"), Some(&Json::Bool(false)));
    assert_eq!(plan.details.get("custom_llm_provider"), Some(&Json::Null));
    let stringly = only_record(&one_record(
        "success",
        r#"{"response_cost":"0.1","cache_hit":"yes"}"#,
    ));
    let stringly_plan = plan_replay(&stringly, &mut clock).unwrap();
    assert_eq!(
        stringly_plan.details.get("response_cost"),
        Some(&Json::Number(Number::from_f64(0.0).unwrap()))
    );
    assert_eq!(
        stringly_plan.details.get("cache_hit"),
        Some(&Json::Bool(false))
    );
    let integer_zero = only_record(&one_record("success", r#"{"response_cost":0}"#));
    let integer_zero_plan = plan_replay(&integer_zero, &mut clock).unwrap();
    assert_eq!(
        integer_zero_plan.details.get("response_cost"),
        Some(&Json::Number(Number::from_f64(0.0).unwrap()))
    );
}

#[test]
fn maps_the_key_hash_into_both_metadata_names() {
    let payload = r#"{"metadata":{"user_api_key_hash":"hash","user_api_key_alias":"alias","user_api_key_user_id":"user","user_api_key_team_id":"team","user_api_key_org_id":"org","user_api_key_end_user_id":"end","spend_logs_metadata":{"run":"r1"}}}"#;
    let record = only_record(&one_record("success", payload));
    let mut clock = counting_clock(0);
    let plan = plan_replay(&record, &mut clock).unwrap();
    let Some(Json::Object(litellm_params)) = plan.details.get("litellm_params") else {
        panic!("litellm_params must be an object");
    };
    let Some(Json::Object(metadata)) = litellm_params.get("metadata") else {
        panic!("metadata must be an object");
    };
    assert_eq!(metadata.len(), 8);
    assert_eq!(
        metadata.get("user_api_key"),
        Some(&Json::Text("hash".to_owned()))
    );
    assert_eq!(
        metadata.get("user_api_key_hash"),
        Some(&Json::Text("hash".to_owned()))
    );
    assert_eq!(
        metadata.get("user_api_key_alias"),
        Some(&Json::Text("alias".to_owned()))
    );
    assert_eq!(
        metadata.get("user_api_key_user_id"),
        Some(&Json::Text("user".to_owned()))
    );
    assert_eq!(
        metadata.get("user_api_key_team_id"),
        Some(&Json::Text("team".to_owned()))
    );
    assert_eq!(
        metadata.get("user_api_key_org_id"),
        Some(&Json::Text("org".to_owned()))
    );
    assert_eq!(
        metadata.get("user_api_key_end_user_id"),
        Some(&Json::Text("end".to_owned()))
    );
    assert_eq!(
        metadata.get("spend_logs_metadata"),
        Some(&Json::Object(IndexMap::from([(
            "run".to_owned(),
            Json::Text("r1".to_owned()),
        )])))
    );
}

#[test]
fn absent_metadata_gives_null_attribution_fields() {
    let record = only_record(&one_record("success", "{}"));
    let mut clock = counting_clock(0);
    let plan = plan_replay(&record, &mut clock).unwrap();
    let Some(Json::Object(litellm_params)) = plan.details.get("litellm_params") else {
        panic!("litellm_params must be an object");
    };
    let Some(Json::Object(metadata)) = litellm_params.get("metadata") else {
        panic!("metadata must be an object");
    };
    assert_eq!(metadata.len(), 8);
    assert!(metadata.values().all(|value| value == &Json::Null));
}

#[test]
fn the_success_response_carries_the_id_and_usage_counts() {
    let payload = r#"{"id":"call-1","prompt_tokens":5,"completion_tokens":2,"total_tokens":7}"#;
    let record = only_record(&one_record("success", payload));
    let mut clock = counting_clock(0);
    let plan = plan_replay(&record, &mut clock).unwrap();
    let ReplayOutcome::Success { response } = plan.outcome else {
        panic!("expected a success outcome");
    };
    let Json::Object(body) = response else {
        panic!("the response must be an object");
    };
    assert_eq!(body.get("id"), Some(&Json::Text("call-1".to_owned())));
    let Some(Json::Object(usage)) = body.get("usage") else {
        panic!("usage must be an object");
    };
    assert_eq!(
        usage.get("prompt_tokens"),
        Some(&Json::Number(Number::from(5_u8)))
    );
    assert_eq!(
        usage.get("completion_tokens"),
        Some(&Json::Number(Number::from(2_u8)))
    );
    assert_eq!(
        usage.get("total_tokens"),
        Some(&Json::Number(Number::from(7_u8)))
    );
}

#[test]
fn missing_usage_counts_default_to_zero() {
    let record = only_record(&one_record("success", "{}"));
    let mut clock = counting_clock(0);
    let plan = plan_replay(&record, &mut clock).unwrap();
    let ReplayOutcome::Success { response } = plan.outcome else {
        panic!("expected a success outcome");
    };
    let Json::Object(body) = response else {
        panic!("the response must be an object");
    };
    assert_eq!(body.get("id"), Some(&Json::Null));
    let Some(Json::Object(usage)) = body.get("usage") else {
        panic!("usage must be an object");
    };
    assert_eq!(
        usage.get("prompt_tokens"),
        Some(&Json::Number(Number::from(0_u8)))
    );
    assert_eq!(
        usage.get("completion_tokens"),
        Some(&Json::Number(Number::from(0_u8)))
    );
    assert_eq!(
        usage.get("total_tokens"),
        Some(&Json::Number(Number::from(0_u8)))
    );
}

#[test]
fn failure_text_prefers_the_record_error() {
    let record = only_record(&one_record("failure", r#"{"error_str":"from payload"}"#));
    let with_record = CallbackLogRecord {
        error: Some("from record".to_owned()),
        ..record
    };
    let mut clock = counting_clock(0);
    let plan = plan_replay(&with_record, &mut clock).unwrap();
    let ReplayOutcome::Failure { error_text } = plan.outcome else {
        panic!("expected a failure outcome");
    };
    assert_eq!(error_text, "from record");
}

#[test]
fn failure_text_falls_back_to_the_payload_error_str() {
    let record = only_record(&one_record("failure", r#"{"error_str":"from payload"}"#));
    let mut clock = counting_clock(0);
    let plan = plan_replay(&record, &mut clock).unwrap();
    let ReplayOutcome::Failure { error_text } = plan.outcome else {
        panic!("expected a failure outcome");
    };
    assert_eq!(error_text, "from payload");
}

#[test]
fn an_empty_failure_text_becomes_the_replay_placeholder() {
    let empty_record_error = CallbackLogRecord {
        error: Some(String::new()),
        ..only_record(&one_record("failure", r#"{"error_str":""}"#))
    };
    let mut clock = counting_clock(0);
    let plan = plan_replay(&empty_record_error, &mut clock).unwrap();
    let ReplayOutcome::Failure { error_text } = plan.outcome else {
        panic!("expected a failure outcome");
    };
    assert_eq!(error_text, REPLAYED_FAILURE);
    let missing = only_record(&one_record("failure", "{}"));
    let missing_plan = plan_replay(&missing, &mut clock).unwrap();
    let ReplayOutcome::Failure {
        error_text: missing_text,
    } = missing_plan.outcome
    else {
        panic!("expected a failure outcome");
    };
    assert_eq!(missing_text, REPLAYED_FAILURE);
}

#[derive(Default)]
struct RecordingTarget {
    seen: Mutex<Vec<String>>,
    failing: Mutex<Vec<usize>>,
}

#[async_trait]
impl ReplayTarget for RecordingTarget {
    async fn replay(&self, plan: ReplayPlan) -> Result<(), ReplayError> {
        let index = {
            let mut seen = self.seen.lock().unwrap();
            let index = seen.len();
            seen.push(plan.init.litellm_call_id.clone());
            index
        };
        if self.failing.lock().unwrap().contains(&index) {
            return Err(ReplayError::Target);
        }
        Ok(())
    }
}

#[tokio::test]
async fn replays_records_in_order_and_indexes_failures() {
    let target = RecordingTarget::default();
    target.failing.lock().unwrap().push(1);
    let body = record_batch(&[
        ("success", r#"{"id":"a"}"#),
        ("failure", r#"{"id":"b"}"#),
        ("success", r#"{"id":"c"}"#),
    ]);
    let records = decoded(&body);
    let mut clock = counting_clock(0);
    let response = replay_batch(&target, &records, &mut clock).await;
    assert_eq!(
        response,
        CallbackLogsResponse {
            processed: 2,
            failed: 1,
            failures: vec![CallbackLogFailure {
                index: 1,
                error: "the replay target failed".to_owned(),
            }],
        }
    );
    assert_eq!(
        target.seen.lock().unwrap().clone(),
        vec!["a".to_owned(), "b".to_owned(), "c".to_owned()]
    );
}

#[tokio::test]
async fn reports_a_plan_error_with_its_index_and_keeps_the_batch() {
    let target = RecordingTarget::default();
    let mut bad = empty_object();
    bad.insert(
        "startTime".to_owned(),
        Json::Number(Number::from(253_402_300_800_i64)),
    );
    let records = vec![
        CallbackLogRecord {
            status: CallbackLogStatus::Success,
            standard_logging_payload: bad,
            error: None,
        },
        CallbackLogRecord {
            status: CallbackLogStatus::Success,
            standard_logging_payload: empty_object(),
            error: None,
        },
    ];
    let mut clock = counting_clock(0);
    let response = replay_batch(&target, &records, &mut clock).await;
    assert_eq!(response.processed, 1);
    assert_eq!(response.failed, 1);
    assert_eq!(response.failures[0].index, 0);
    assert_eq!(response.failures[0].error, "year 10000 is out of range");
}

#[derive(Default)]
struct RecordingEmitter {
    emissions: AtomicUsize,
}

impl PayloadEmitter for RecordingEmitter {
    fn emit(&self, _payload: &StandardLoggingPayload) -> Result<(), EmitError> {
        self.emissions.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

#[derive(Default)]
struct RecordingFailureLogger {
    payloads: Mutex<Vec<Arc<StandardLoggingPayload>>>,
}

#[async_trait]
impl CallbackLogger for RecordingFailureLogger {
    fn callback_name(&self) -> &str {
        "recording_failure"
    }

    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.payloads
            .lock()
            .unwrap()
            .push(Arc::clone(&event.payload));
        Ok(())
    }
}

fn payload_builder(redactor: &Arc<Redactor>) -> PayloadBuilder {
    PayloadBuilder::new(PayloadBuilderConfig {
        sources: Arc::new(PayloadSources::default()),
        settings: PayloadSettings::default(),
        redactor: Arc::clone(redactor),
        normalizer: Arc::new(Normalizer::new().unwrap()),
        truncator: Base64Truncator::new(0).unwrap(),
        privacy: PrivacySettings::default(),
    })
}

fn replayer() -> (
    CallbackReplayer,
    Arc<RecordingEmitter>,
    Arc<RecordingFailureLogger>,
) {
    let redactor = Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap());
    let payload = payload_builder(&redactor);
    let mut callbacks = CallbackRegistry::new(16);
    let logger = Arc::new(RecordingFailureLogger::default());
    let sink: Arc<dyn CallbackLogger> = Arc::<RecordingFailureLogger>::clone(&logger);
    assert_eq!(
        callbacks.register(
            CallbackIdentity {
                class_name: "recording_failure".to_owned(),
                attributes: IndexMap::new(),
            },
            CallbackSink::Logger(sink),
            CallbackList::Failure,
        ),
        Registration::Registered
    );
    let registry = Arc::new(callbacks);
    let emitter = Arc::new(RecordingEmitter::default());
    let lifecycle = Arc::new(LoggingLifecycle::new(LoggingLifecycleConfig {
        registry: Arc::clone(&registry),
        payload,
        stream_assembler: Arc::new(ChatStreamAssembler),
        success_clock: Arc::new(SystemClock),
        failure_clock: Arc::new(SystemClock),
        executor: Arc::new(BlockingFailureExecutor {
            tasks: TaskTracker::new(),
        }),
        baseline: None,
        flush: None,
        special_listeners: Vec::new(),
        counters: Vec::<Arc<dyn CallbackFailureCounter + Send + Sync>>::new(),
        excluded_fields: Vec::new(),
        known_callback: Arc::new(|_name: &str| false),
        emitter: Arc::<RecordingEmitter>::clone(&emitter),
    }));
    (
        CallbackReplayer::new(lifecycle, registry, redactor),
        emitter,
        logger,
    )
}

#[tokio::test]
async fn replays_success_and_failure_through_the_logging_lifecycle() {
    let (target, emitter, logger) = replayer();
    let mut clock = counting_clock(0);
    let success = only_record(&one_record(
        "success",
        r#"{"id":"call-1","model":"gpt-4o","call_type":"acompletion","response_cost":0.001,"startTime":1700000000.0,"endTime":1700000001.0}"#,
    ));
    target
        .replay(plan_replay(&success, &mut clock).unwrap())
        .await
        .unwrap();
    assert_eq!(emitter.emissions.load(Ordering::Relaxed), 1);
    let failure = only_record(&one_record(
        "failure",
        r#"{"id":"call-2","model":"gpt-4o","response_cost":0.001,"error_str":"upstream exploded"}"#,
    ));
    target
        .replay(plan_replay(&failure, &mut clock).unwrap())
        .await
        .unwrap();
    let delivered = logger.payloads.lock().unwrap();
    assert_eq!(delivered.len(), 1);
    let information = delivered[0].error_information.as_ref().unwrap();
    assert_eq!(information.error_class, Some(Some("Exception".to_owned())));
    assert_eq!(
        information.error_message,
        Some(Some("upstream exploded".to_owned()))
    );
}
