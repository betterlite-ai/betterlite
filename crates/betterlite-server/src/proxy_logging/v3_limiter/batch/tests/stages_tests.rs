use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fmt::Debug;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_core::api::batch_enqueued_reserve::store::BatchEnqueuedReserveError;
use betterlite_core::api::batch_input_accounting::calls::BatchAccountingCallError;
use betterlite_core::api::batch_input_accounting::error::{
    BatchHttpError, BatchInputAccountingError, BatchManagedFileError,
};
use betterlite_core::api::batch_input_accounting::ports::BatchFileFetch;
use betterlite_core::api::batch_limit_counters::BatchLimitCountersError;
use betterlite_core::api::batch_limit_descriptors::BatchLimitError;
use betterlite_core::api::batch_precall::ports::BatchPrecallStages as _;
use betterlite_core::api::batch_precall::result::{BatchDiagnostic, BatchDiagnosticLevel};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_rate_limit::fail_closed::RateLimitUnverifiableError;
use betterlite_rate_limit::pre_call_hook::PreCallHookError;
use betterlite_rate_limit::request_stash::RequestStashSlot;
use betterlite_rate_limit::settlement_and_rollback::SettlementError;
use betterlite_rate_limit::windowed_admission::WindowedAdmissionError;
use tracing::field::{Field, Visit};
use tracing::subscriber::with_default;
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};

use super::super::ports::LimiterPortError;
use super::super::ports::stash::SlotBatchStash;
use super::super::stages::{BatchStages, StageError};
use super::{FILE, Rig, auth, batch_data, hook_request, number, rig, rig_fetch};

type TestCounter = BatchLimitCountersError<LimiterPortError, BatchEnqueuedReserveError, Infallible>;
type TestAccounting = BatchInputAccountingError<
    BatchAccountingCallError<LimiterPortError, Infallible>,
    Infallible,
    Infallible,
>;
type TestStage = StageError<Infallible>;

async fn provider_run(provider: &str, content: &str) -> (usize, Option<Json>) {
    let case = rig(content);
    let fields = auth(r#"{"api_key":"key-1","tpm_limit":20}"#);
    let mut data = batch_data();
    data.insert(
        "custom_llm_provider".to_owned(),
        Json::Text(provider.to_owned()),
    );
    let stash = RequestStashSlot::default();
    case.limiter
        .hook
        .pre_call_hook(hook_request(&fields, &mut data, &stash))
        .await
        .unwrap();
    (
        case.fetches.load(Ordering::SeqCst),
        case.cache.get_cache("{api_key:key-1}:tokens", true),
    )
}

#[tokio::test]
async fn batch_limiter_accounts_batches_for_supported_providers() {
    let expected = (1_usize, Some(number(10_i64)));
    assert_eq!(provider_run("openai", FILE).await, expected);
    assert_eq!(provider_run("azure", FILE).await, expected);
    assert_eq!(provider_run("vertex_ai", FILE).await, expected);
}

#[tokio::test]
async fn batch_limiter_swallows_unsupported_provider_reads() {
    assert_eq!(provider_run("bedrock", FILE).await, (0_usize, None));
    assert_eq!(provider_run("", FILE).await, (0_usize, None));
}

#[tokio::test]
async fn batch_limiter_raises_file_http_errors_as_unverifiable() {
    let case = rig_fetch(BatchFileFetch::Http(BatchHttpError {
        status: 403_u16,
        detail: Json::Text("blocked".to_owned()),
    }));
    let fields = auth(r#"{"api_key":"key-1","tpm_limit":20}"#);
    let stash = RequestStashSlot::default();
    let mut data = batch_data();
    let result = case
        .limiter
        .hook
        .pre_call_hook(hook_request(&fields, &mut data, &stash))
        .await;
    let failed = result.unwrap_err();
    let PreCallHookError::Admission(WindowedAdmissionError::Unverifiable(error)) = failed else {
        panic!("expected unverifiable, got {failed:?}");
    };
    assert_eq!(error.status_code, 403_u16);
    assert_eq!(
        error.detail,
        BTreeMap::from([(String::from("error"), String::from("blocked"))])
    );
}

#[tokio::test]
async fn batch_limiter_swallows_non_http_file_failures() {
    let case = rig_fetch(BatchFileFetch::NotBytes {
        kind: String::from("str"),
    });
    let fields = auth(r#"{"api_key":"key-1","tpm_limit":20}"#);
    let stash = RequestStashSlot::default();
    let mut data = batch_data();
    case.limiter
        .hook
        .pre_call_hook(hook_request(&fields, &mut data, &stash))
        .await
        .unwrap();
    assert_eq!(case.fetches.load(Ordering::SeqCst), 1_usize);
    assert_eq!(case.cache.get_cache("{api_key:key-1}:tokens", true), None);
}

fn unverifiable_port() -> LimiterPortError {
    LimiterPortError::Settlement(SettlementError::Unverifiable(RateLimitUnverifiableError {
        status_code: 429_u16,
        detail: BTreeMap::from([(String::from("error"), String::from("check failed"))]),
    }))
}

fn stage_http(case: &Rig, error: &TestStage) -> Option<BatchHttpError> {
    let stash = Arc::new(SlotBatchStash(RequestStashSlot::default()));
    let stages = BatchStages(case.batch.as_ref(), stash);
    stages.http(error)
}

#[test]
fn batch_limiter_stage_errors_map_unverifiable_limiter_failures() {
    let case = rig(FILE);
    let expected = BatchHttpError {
        status: 429_u16,
        detail: Json::Object(JsonObject::from([(
            String::from("error"),
            Json::Text(String::from("check failed")),
        )])),
    };
    let port = unverifiable_port();
    assert_eq!(
        port.unverifiable().map(|error| error.status_code),
        Some(429_u16)
    );
    let counter: TestCounter = BatchLimitCountersError::Limits(port);
    assert_eq!(
        stage_http(&case, &StageError::Counter(Box::new(counter))),
        Some(expected.clone())
    );
    let nested: BatchLimitError<LimiterPortError, Infallible> =
        BatchLimitError::Limits(unverifiable_port());
    let descriptor = LimiterPortError::Descriptors(Box::new(nested));
    assert_eq!(
        stage_http(&case, &StageError::Descriptor(Box::new(descriptor))),
        Some(expected)
    );
}

#[test]
fn batch_limiter_stage_errors_map_accounting_http_failures() {
    let case = rig(FILE);
    let http = BatchHttpError {
        status: 403_u16,
        detail: Json::Text("denied".to_owned()),
    };
    let accounting: TestAccounting = BatchInputAccountingError::Http(http.clone());
    assert_eq!(
        stage_http(&case, &StageError::Accounting(Box::new(accounting))),
        Some(http)
    );
}

#[test]
fn batch_limiter_stage_errors_map_other_failures_to_no_http_error() {
    let case = rig(FILE);
    let managed: TestAccounting =
        BatchInputAccountingError::Managed(BatchManagedFileError::HookMissing);
    let store: TestCounter =
        BatchLimitCountersError::Store(BatchEnqueuedReserveError::StoredCounter);
    let unlimited: TestCounter =
        BatchLimitCountersError::Limits(LimiterPortError::UnexpectedAnswer);
    let descriptor: TestStage =
        StageError::Descriptor(Box::new(LimiterPortError::UnknownCode("bad".to_owned())));
    let unsupported: TestStage = StageError::UnsupportedProvider(Box::<str>::from("bedrock"));
    assert_eq!(
        stage_http(&case, &StageError::Accounting(Box::new(managed))),
        None
    );
    assert_eq!(
        stage_http(&case, &StageError::Counter(Box::new(store))),
        None
    );
    assert_eq!(
        stage_http(&case, &StageError::Counter(Box::new(unlimited))),
        None
    );
    assert_eq!(stage_http(&case, &descriptor), None);
    assert_eq!(stage_http(&case, &unsupported), None);
    assert_eq!(stage_http(&case, &StageError::Unexpected), None);
}

#[test]
fn batch_limiter_nested_unverifiable_descriptor_failures_report_none() {
    let port = LimiterPortError::Descriptors(Box::new(BatchLimitError::Limits(
        LimiterPortError::UnexpectedAnswer,
    )));
    assert!(port.unverifiable().is_none());
    let batch: BatchLimitError<LimiterPortError, Infallible> =
        BatchLimitError::Limits(unverifiable_port());
    assert_eq!(
        LimiterPortError::Descriptors(Box::new(batch))
            .unverifiable()
            .map(|error| error.status_code),
        Some(429_u16)
    );
}

#[test]
fn batch_limiter_http_details_flatten_to_scalar_text() {
    let detail = Json::Object(JsonObject::from([
        (String::from("text"), Json::Text(String::from("hello"))),
        (String::from("null"), Json::Null),
        (String::from("flag"), Json::Bool(true)),
        (String::from("count"), number(42_i64)),
        (
            String::from("list"),
            Json::List(vec![Json::Text(String::from("a"))]),
        ),
        (
            String::from("object"),
            Json::Object(JsonObject::from([(
                String::from("k"),
                Json::Text(String::from("v")),
            )])),
        ),
    ]));
    let mapped = super::super::http_to_unverifiable(BatchHttpError {
        status: 418_u16,
        detail,
    });
    assert_eq!(mapped.status_code, 418_u16);
    assert_eq!(
        mapped.detail,
        BTreeMap::from([
            (String::from("text"), String::from("hello")),
            (String::from("null"), String::new()),
            (String::from("flag"), String::from("true")),
            (String::from("count"), String::from("42")),
            (String::from("list"), String::from(r#"["a"]"#)),
            (String::from("object"), String::from(r#"{"k":"v"}"#)),
        ])
    );
}

#[test]
fn batch_limiter_non_object_http_details_use_error_field() {
    let mapped = super::super::http_to_unverifiable(BatchHttpError {
        status: 400_u16,
        detail: Json::Text(String::from("plain")),
    });
    assert_eq!(
        mapped.detail,
        BTreeMap::from([(String::from("error"), String::from("plain"))])
    );
}

struct MessageVisitor(String);

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

struct Capture(Arc<Mutex<Vec<(Level, String)>>>);

impl<S: Subscriber> Layer<S> for Capture {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let mut visitor = MessageVisitor(String::new());
        event.record(&mut visitor);
        let line = (*event.metadata().level(), visitor.0);
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(line);
    }
}

#[test]
fn batch_limiter_log_diagnostics_emits_matching_levels() {
    let lines = Arc::new(Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::registry().with(Capture(Arc::clone(&lines)));
    let diagnostics = vec![
        BatchDiagnostic {
            level: BatchDiagnosticLevel::Debug,
            message: String::from("debug line"),
        },
        BatchDiagnostic {
            level: BatchDiagnosticLevel::Error,
            message: String::from("error line"),
        },
    ];
    with_default(subscriber, || super::super::log_diagnostics(&diagnostics));
    let captured = lines.lock().unwrap_or_else(PoisonError::into_inner).clone();
    assert_eq!(
        captured,
        vec![
            (Level::DEBUG, String::from("debug line")),
            (Level::ERROR, String::from("error line")),
        ]
    );
}
