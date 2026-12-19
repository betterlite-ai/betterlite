use std::future::ready;
use std::sync::Mutex;

use betterlite_config::collector::TracebackPolicy;
use betterlite_db::baseline::flush::queue::BaselineQueue;
use betterlite_db::redis_spend::log_row::{SpendLogRow, SpendLogValue};
use betterlite_db::request_usage::AutorouterQueues;
use betterlite_db::request_usage::queues::UsageQueue;
use betterlite_db::spend_log_storage::batch_claim::{
    BatchChargeRow, BatchClaimTable, SpendLogAttachment,
};
use betterlite_db::spend_log_storage::rows::SpendLogQueue;
use betterlite_db::spend_log_storage::{SpendLogFuture, SpendLogWriteError, SpendLogsWriter};
use betterlite_db::spend_writer::accounting::{
    AdmissionFuture, SpendAccounting, SpendAccountingAdmission,
};
use betterlite_db::spend_writer::settings::SpendWriterSettings;
use betterlite_db::spend_writer::{
    DbSpendUpdateWriter, NoSpendWriterFailureSink, SpendWriterQueues,
};
use betterlite_logging::end_user::EndUserCostTrackingSettings;
use betterlite_logging::payload::deps::SystemPayloadClock;
use betterlite_logging::spend_bodies::SpendStoragePolicy;
use betterlite_logging::spend_bodies::session::SpendTimestamp;
use betterlite_logging::spend_sanitize::SpendSanitizePolicy;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::price_lookup::{PriceLookup, PriceRecord, PricedModel};
use betterlite_models::savings_pricing::context::ModelIdentity;
use chrono::DateTime;
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use tokio::sync::watch;

use super::super::write::FailureSpendWrite as _;
use super::super::write::{DatabaseFailureSpendWrite, FailureSpend};
use super::support::object;
use crate::spend::payload::SpendPayloadSettings;
use crate::spend::runtime::pricing::{PriceFuture, SpendPricingSource};

#[derive(Debug, thiserror::Error)]
#[error("a failure spend row is never a batch cost row")]
struct NotABatchRow;

const ROUTED_FAILURE_REQUEST: &str = r#"{"model": "gpt-4o", "custom_llm_provider": "openai", "litellm_params": {"metadata": {"routing_decision": {"router_model_name": "auto-router", "savings_baseline_model": "anthropic/claude-opus-5"}, "user_api_key": "0000000000000000000000000000000000000000000000000000000000000000", "user_api_key_hash": "0000000000000000000000000000000000000000000000000000000000000000", "user_api_key_user_id": "user-1"}}}"#;

impl SpendLogWriteError for NotABatchRow {
    fn is_transient(&self) -> bool {
        false
    }

    fn is_data_rejection(&self) -> bool {
        false
    }

    fn is_service_unavailable(&self) -> bool {
        false
    }

    fn is_deadlock(&self) -> bool {
        false
    }

    fn is_database(&self) -> bool {
        false
    }
}

impl SpendLogsWriter for NotABatchRow {
    type Error = Self;

    fn insert_rows<'call>(
        &'call self,
        _rows: &'call [SpendLogRow],
    ) -> SpendLogFuture<'call, Result<usize, Self::Error>> {
        Box::pin(async { panic!("a failure spend row never reaches the batch cost claim") })
    }
}

impl BatchClaimTable for NotABatchRow {
    fn find_batch_row<'call>(
        &'call self,
        _request_id: &'call str,
    ) -> SpendLogFuture<'call, Result<Option<BatchChargeRow>, Self::Error>> {
        Box::pin(async { panic!("a failure spend row never reaches the batch cost claim") })
    }

    fn take_over<'call>(
        &'call self,
        _data: &'call SpendLogRow,
        _request_id: &'call str,
    ) -> SpendLogFuture<'call, Result<usize, Self::Error>> {
        Box::pin(async { panic!("a failure spend row never reaches the batch cost claim") })
    }
}

#[derive(Default)]
struct RecordingAdmission {
    work: Mutex<Vec<SpendAccounting>>,
}

impl RecordingAdmission {
    fn work(&self) -> Vec<SpendAccounting> {
        self.work.lock().expect("the admission log").clone()
    }
}

impl SpendAccountingAdmission for RecordingAdmission {
    fn admit(&self, work: SpendAccounting) -> AdmissionFuture<'_> {
        Box::pin(async move {
            self.work.lock().expect("the admission log").push(work);
            Ok(())
        })
    }
}

fn payload_settings() -> SpendPayloadSettings {
    SpendPayloadSettings {
        storage: SpendStoragePolicy {
            sanitize: SpendSanitizePolicy {
                store_bodies: false,
                max_string_length: 2048,
            },
            turn_off_message_logging: false,
        },
        missing_session_id: None,
        end_user: EndUserCostTrackingSettings::default(),
    }
}

fn timestamp(text: &str) -> SpendTimestamp {
    SpendTimestamp::Aware(DateTime::parse_from_rfc3339(text).expect("the fixture is rfc3339"))
}

struct NoPrices;

impl PriceLookup for NoPrices {
    fn effective_model_info(
        &self,
        _model: &str,
        _custom_llm_provider: Option<&str>,
    ) -> Option<PriceRecord> {
        None
    }

    fn raw_cost_map_entry(&self, _key: &str) -> Option<PriceRecord> {
        None
    }

    fn effective_priced_model(
        &self,
        _model: &str,
        _custom_llm_provider: Option<&str>,
    ) -> Option<PricedModel> {
        None
    }
}

struct TestPricing {
    lookup: NoPrices,
    zone: TimeZoneDatabase,
}

impl SpendPricingSource for TestPricing {
    fn resolve_model(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Option<ModelIdentity> {
        Some(ModelIdentity {
            model: model.to_owned(),
            provider: custom_llm_provider.unwrap_or_default().to_owned(),
        })
    }

    fn deployment_price(&self, _deployment_id: Option<&str>, _model: &str) -> PriceFuture<'_> {
        Box::pin(ready(None::<PricedModel>))
    }

    fn public_lookup(&self) -> &dyn PriceLookup {
        &self.lookup
    }

    fn zone(&self) -> &TimeZoneDatabase {
        &self.zone
    }
}

fn test_pricing() -> TestPricing {
    TestPricing {
        lookup: NoPrices,
        zone: TimeZoneDatabase::none(),
    }
}

fn failure_writer<'work>(
    table: &'work NotABatchRow,
    queue: &'work SpendLogQueue,
    admission: &'work RecordingAdmission,
    turns: Option<AutorouterQueues<'work>>,
) -> DbSpendUpdateWriter<'work, NotABatchRow> {
    DbSpendUpdateWriter {
        settings: SpendWriterSettings::default(),
        queues: SpendWriterQueues {
            entity: None,
            daily_user: None,
            daily_end_user: None,
            daily_agent: None,
            daily_team: None,
            daily_org: None,
            daily_tag: None,
            tool_usage: None,
            model_usage: None,
            discovery: None,
            turns,
        },
        attachment: Some(SpendLogAttachment { table, queue }),
        failures: &NoSpendWriterFailureSink,
        admission,
    }
}

fn failure_spend(request_data: &JsonObject) -> FailureSpend<'_> {
    FailureSpend {
        request_data,
        response_result: "the provider is down",
        response_cost: Decimal::from(1_i32),
        token: Some("hashed-key"),
        user_id: Some("user-1"),
        end_user_id: None,
        team_id: Some("team-1"),
        org_id: Some("org-1"),
        project_id: Some("project-1"),
        start_time: timestamp("2024-01-01T00:00:00Z"),
        end_time: timestamp("2024-01-01T00:00:01Z"),
    }
}

fn assert_failure_attribution(queue: &SpendLogQueue, admission: &RecordingAdmission) {
    let rows = queue.dequeue(1);
    assert_eq!(rows.len(), 1, "the failure log waits for the flush");
    assert_eq!(
        rows[0].get("organization_id"),
        Some(&SpendLogValue::Text("org-1".to_owned()))
    );
    assert_eq!(
        rows[0].get("team_id"),
        Some(&SpendLogValue::Text("team-1".to_owned()))
    );
    let charged_work = admission.work();
    assert_eq!(
        charged_work.len(),
        1,
        "the charge reaches the accounting worker"
    );
    assert_eq!(charged_work[0].project_id.as_deref(), Some("project-1"));
    assert_eq!(charged_work[0].org_id.as_deref(), Some("org-1"));
}

async fn record_failure(
    writer: &DbSpendUpdateWriter<'_, NotABatchRow>,
    pricing: &TestPricing,
    session_uuid: &str,
    request_data: &JsonObject,
) -> bool {
    let (_sender, tracebacks) = watch::channel(TracebackPolicy::default());
    let spend = failure_spend(request_data);
    DatabaseFailureSpendWrite {
        writer,
        settings: payload_settings(),
        cache: None,
        clock: &SystemPayloadClock,
        session_uuid,
        tracebacks: &tracebacks,
        pricing,
    }
    .record(&spend)
    .await
}

#[tokio::test]
async fn a_failure_row_joins_the_log_queue_and_keeps_its_project_and_org() {
    let table = NotABatchRow;
    let queue = SpendLogQueue::new(usize::MAX);
    let admission = RecordingAdmission::default();
    let writer = failure_writer(&table, &queue, &admission, None);
    let pricing = test_pricing();
    let request_data = object(
        r#"{"model": "gpt-4o",
            "litellm_params": {"metadata": {"status": "failure"}}}"#,
    );
    assert!(
        record_failure(
            &writer,
            &pricing,
            "00000000-0000-0000-0000-000000000001",
            &request_data,
        )
        .await,
        "the failure row owns its charge"
    );
    assert_failure_attribution(&queue, &admission);
}

#[tokio::test]
async fn failure_write_enqueues_the_auto_router_turn() {
    let table = NotABatchRow;
    let queue = SpendLogQueue::new(usize::MAX);
    let turns = UsageQueue::new(10).expect("the turn queue");
    let baseline = BaselineQueue::new(10).expect("the baseline queue");
    let admission = RecordingAdmission::default();
    let writer = failure_writer(
        &table,
        &queue,
        &admission,
        Some(AutorouterQueues {
            turns: &turns,
            baseline: &baseline,
            logs: &queue,
        }),
    );
    let pricing = test_pricing();
    let request_data = object(ROUTED_FAILURE_REQUEST);
    assert!(record_failure(&writer, &pricing, "sess-failure", &request_data).await);
    let queued = turns.drain(10);
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].router_name, "auto-router");
    assert_eq!(queued[0].session_id, "sess-failure");
    assert_eq!(queued[0].user_id, "user-1");
    assert!(baseline.lease(usize::MAX).records.is_empty());
}
