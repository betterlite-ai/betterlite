#![cfg(test)]

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Duration;

use betterlite_cache::backend::memory::MemoryCacheOps as _;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::logging_privacy::Settings as PrivacySettings;
use betterlite_config::sections::service_callback::SettingsValues;
use betterlite_config::types::Config;
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_db::budget_reset_policy::rollover::RolloverPolicy;
use betterlite_db::budget_sweep::phase::ResetPhase;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::spend_retention::batches::settings::DurationParser;
use betterlite_db::spend_retention::runner::clock::SystemCleanupClock;
use betterlite_db::team_window_reset::cache::WindowCounterCache as _;
use betterlite_db::team_window_reset::window_cache_roll::WindowDurationSeconds;
use betterlite_error::normalize::Normalizer;
use betterlite_logging::logging_metadata::base64::Base64Truncator;
use betterlite_logging::logging_service_events::clock::SystemClock;
use betterlite_logging::logging_service_events::pipeline::ServicePipeline;
use betterlite_logging::logging_service_events::pod_lock::PipelineSlot;
use betterlite_logging::logging_service_events::sink::{ServiceEventError, ServiceEventSink};
use betterlite_logging::logging_service_events::types::{
    ServiceEvent, ServiceEventMetadata, ServiceType,
};
use betterlite_logging::logging_service_events::wiring::{
    LoggingInputs, LoggingWiring, SuccessInputs,
};
use betterlite_logging::logging_streams::assembler::ChatStreamAssembler;
use betterlite_logging::payload::builder::PayloadBuilderConfig;
use betterlite_logging::payload::deps::{PayloadSettings, PayloadSources};
use betterlite_logging::registry::CallbackRegistry;
use betterlite_models::decisions::Json;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_redis_fixture::server::RedisFixture;
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;

use super::{ResetPhaseBuild, ResetPhaseInputs, ResetPhasesError, RolloverReader, reset_phases};
use crate::background_jobs::adapters::reset_caches::ResetCaches;
use crate::background_jobs::adapters::reset_caches::tests::memory_caches;
use crate::background_jobs::adapters::spend_flush::tests::support::{Database, redis_cache};
use crate::background_jobs::bodies::adapters::DurationAdapter;
use crate::background_jobs::bodies::ports::ResetPhasePort as _;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::job_scheduler::BoxFuture;

const DUE_KEY_RESET_AT: &str = "2025-12-30 00:00:00";

#[derive(Default)]
struct RecordingSink {
    events: Mutex<Vec<ServiceEvent>>,
}

impl ServiceEventSink for RecordingSink {
    fn emit(&self, event: &ServiceEvent) -> Result<(), ServiceEventError> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event.clone());
        Ok(())
    }
}

struct Harness {
    database: Database,
    config: Config,
    environment: BTreeMap<String, String>,
    handle: DatabaseHandle,
    caches: ResetCaches,
    pipeline: PipelineSlot,
    timezones: TimeZoneDatabase,
}

impl Harness {
    async fn open() -> Self {
        let database = Database::open().await;
        let config = ConfigLoader {
            lookup: BTreeMap::<String, String>::new(),
        }
        .load("{}")
        .unwrap();
        let handle = DatabaseHandle {
            store: Arc::clone(&database.store),
            reader: Arc::clone(&database.store),
            availability: Arc::new(Availability::default()),
            reconnect: None,
        };
        Self {
            database,
            config,
            environment: BTreeMap::new(),
            handle,
            caches: memory_caches(),
            pipeline: PipelineSlot {
                pipeline: Arc::default(),
            },
            timezones: TimeZoneDatabase::from_env(),
        }
    }

    fn build(&self, rollover: RolloverReader) -> ResetPhaseBuild {
        reset_phases(ResetPhaseInputs {
            config: &self.config,
            environment: &self.environment,
            database: &self.handle,
            caches: &self.caches,
            pipeline: &self.pipeline,
            rollover,
            timezones: &self.timezones,
        })
        .unwrap()
    }

    async fn close(self) {
        let handle = self.handle;
        drop(handle);
        self.database.close().await;
    }
}

fn rollover_answer(enabled: bool) -> RolloverReader {
    Arc::new(move || -> BoxFuture<'static, RolloverPolicy> {
        Box::pin(async move { RolloverPolicy { enabled } })
    })
}

fn logging_wiring(sink: Arc<RecordingSink>) -> LoggingWiring {
    let settings = SettingsValues {
        service_callbacks: Vec::new(),
        log_level: "info".to_owned(),
        json_logs: false,
        max_queue_size: 8,
        concurrency: 2,
        event_timeout: Duration::from_secs(5),
    };
    let payload = PayloadBuilderConfig {
        sources: Arc::new(PayloadSources::default()),
        settings: PayloadSettings::default(),
        redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
        normalizer: Arc::new(Normalizer::new().unwrap()),
        truncator: Base64Truncator::new(4_096).unwrap(),
        privacy: Arc::new(PrivacySettings::default()),
    };
    LoggingWiring::start(LoggingInputs {
        settings: &settings,
        clock: Arc::new(SystemClock),
        sink,
        registry: Arc::new(RwLock::new(CallbackRegistry::new(8))),
        stream_assembler: Arc::new(ChatStreamAssembler),
        success: SuccessInputs {
            payload,
            excluded_fields: Vec::new(),
            known_callback: Arc::new(|_: &str| false),
            cost: None,
        },
    })
    .unwrap()
}

async fn key_spend(harness: &Harness) -> Option<String> {
    harness
        .database
        .text("SELECT spend::text FROM \"LiteLLM_VerificationToken\" WHERE token = 'k1'")
        .await
}

async fn seed_due_key(harness: &Harness, spend: u32, max_budget: u32) {
    let sql = format!(
        "INSERT INTO \"LiteLLM_VerificationToken\" (token, spend, max_budget, budget_duration, budget_reset_at) VALUES ('k1', {spend}, {max_budget}, '1d', '{DUE_KEY_RESET_AT}');"
    );
    harness.database.execute(&sql).await;
}

fn count_field(metadata: &ServiceEventMetadata, field: &str) -> Option<u64> {
    let Some(Json::Number(number)) = metadata.fields.get(field) else {
        return None;
    };
    number.as_u64()
}

fn install_pipeline(harness: &Harness) -> (Arc<RecordingSink>, Arc<ServicePipeline>) {
    let sink = Arc::new(RecordingSink::default());
    let wiring = logging_wiring(Arc::clone(&sink));
    let pipeline = Arc::clone(&wiring.pipeline);
    let Ok(()) = harness.pipeline.pipeline.set(Arc::clone(&pipeline)) else {
        panic!("the slot starts empty");
    };
    (sink, pipeline)
}

#[tokio::test]
async fn reset_phases_reset_an_expired_key_budget() {
    let harness = Harness::open().await;
    seed_due_key(&harness, 10, 100).await;
    let caches = &harness.caches;
    caches
        .spend_counters
        .in_memory_cache
        .set_cache("spend:key:k1", CacheValue::Float(10.0_f64), None)
        .unwrap();
    caches
        .spend_counters
        .in_memory_cache
        .set_cache("spend:key:k2", CacheValue::Float(2.0_f64), None)
        .unwrap();
    let build = harness.build(rollover_answer(false));
    build.phases.run(ResetPhase::Keys).await.unwrap();
    assert_eq!(key_spend(&harness).await.as_deref(), Some("0"));
    assert_eq!(
        caches
            .spend_counters
            .async_get_cache("spend:key:k1", true)
            .await,
        None
    );
    assert!(
        caches
            .spend_counters
            .async_get_cache("spend:key:k2", true)
            .await
            .is_some()
    );
    drop(build);
    harness.close().await;
}

#[tokio::test]
async fn reset_phases_read_the_rollover_each_run() {
    let harness = Harness::open().await;
    seed_due_key(&harness, 20, 10).await;
    let answers = Arc::new(Mutex::new(VecDeque::from([true, false])));
    let reader_answers = Arc::clone(&answers);
    let rollover: RolloverReader = Arc::new(move || -> BoxFuture<'static, RolloverPolicy> {
        let enabled = reader_answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .unwrap_or(false);
        Box::pin(async move { RolloverPolicy { enabled } })
    });
    let build = harness.build(rollover);
    build.phases.run(ResetPhase::Keys).await.unwrap();
    assert_eq!(key_spend(&harness).await.as_deref(), Some("10"));
    let reset = format!(
        "UPDATE \"LiteLLM_VerificationToken\" SET budget_reset_at = '{DUE_KEY_RESET_AT}' WHERE token = 'k1'"
    );
    harness.database.execute(&reset).await;
    build.phases.run(ResetPhase::Keys).await.unwrap();
    assert_eq!(key_spend(&harness).await.as_deref(), Some("0"));
    assert!(
        answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    );
    drop(build);
    harness.close().await;
}

#[tokio::test]
async fn reset_phases_report_to_the_pipeline() {
    let harness = Harness::open().await;
    seed_due_key(&harness, 10, 100).await;
    let (sink, pipeline) = install_pipeline(&harness);
    let build = harness.build(rollover_answer(false));
    build.phases.run(ResetPhase::Keys).await.unwrap();
    let report = pipeline.stop().await;
    assert_eq!(report.accepted, 1);
    assert_eq!(report.completed, 1);
    {
        let events = sink.events.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.payload.service, ServiceType::ResetBudgetJob);
        assert_eq!(event.payload.call_type, "reset_budget_keys");
        assert!(!event.payload.is_error);
        assert_eq!(event.payload.error, None);
        let metadata = event.payload.event_metadata.as_ref().unwrap();
        assert_eq!(count_field(metadata, "num_keys_found"), Some(1));
        assert_eq!(count_field(metadata, "num_keys_updated"), Some(1));
        assert_eq!(count_field(metadata, "num_keys_failed"), Some(0));
    };
    drop(build);
    harness.close().await;
}

#[tokio::test]
async fn reset_phases_reject_invalid_limits() {
    let mut harness = Harness::open().await;
    harness.environment.insert(
        "RESET_BUDGET_JOB_BATCH_SIZE".to_owned(),
        "not-a-number".to_owned(),
    );
    let inputs = ResetPhaseInputs {
        config: &harness.config,
        environment: &harness.environment,
        database: &harness.handle,
        caches: &harness.caches,
        pipeline: &harness.pipeline,
        rollover: rollover_answer(false),
        timezones: &harness.timezones,
    };
    let Err(error) = reset_phases(inputs) else {
        panic!("an invalid reset limit must be rejected");
    };
    assert!(matches!(error, ResetPhasesError::Limits(_)));
    harness.close().await;
}

#[test]
fn reset_phases_durations_share_the_cleanup_parser() {
    let adapter = DurationAdapter {
        timezone: None,
        database: TimeZoneDatabase::from_env(),
        clock: Arc::new(SystemCleanupClock),
    };
    assert_eq!(
        DurationParser::duration_seconds(&adapter, "1d").unwrap(),
        86_400_i64
    );
    assert_eq!(
        WindowDurationSeconds::duration_seconds(&adapter, "2h").unwrap(),
        7_200_i64
    );
}

#[tokio::test]
async fn reset_phases_window_counters_write_both_tiers() {
    let fixture = RedisFixture::start().await.unwrap();
    let caches = memory_caches();
    let redis = redis_cache(&fixture).await;
    caches
        .spend_counters
        .attach_redis_cache(Some(Arc::clone(&redis)), None);
    let reader = memory_caches();
    reader.spend_counters.attach_redis_cache(Some(redis), None);
    let bare = memory_caches();
    let key = "spend:window:b1";
    let amount = Decimal::new(125, 1);
    bare.set_redis(key, amount).await.unwrap();
    caches.set_memory(key, amount);
    let stored = caches
        .spend_counters
        .in_memory_cache
        .get_cache(key)
        .unwrap();
    assert!(
        matches!(stored, Some(CacheValue::Float(value)) if value.to_bits() == 12.5_f64.to_bits())
    );
    assert_eq!(caches.read(key).await.unwrap(), Some(amount));
    caches.set_redis(key, amount).await.unwrap();
    assert_eq!(reader.read(key).await.unwrap(), Some(amount));
}
