#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use betterlite_cache::write_completion::tracker::CACHE_WRITE_FLUSH_TIMEOUT;
use indexmap::IndexMap;
use rstest::rstest;
use thiserror::Error;
use tokio::runtime::Builder;
use tokio::sync::Notify;
use tokio::task::yield_now;
use tokio::time::{Duration, Instant, advance};

use super::error::AdaptivePersistenceError;
use super::flush::{FlushKind, flush};
use super::key::{SessionKey, StateKey};
use super::lifecycle::{cancel_sync_task, shutdown, start};
use super::load::{LoadReport, cells_snapshot, load_state_from_db, pick_model};
use super::service::{AdaptivePersistence, AdaptivePersistenceParts, QueueSize};
use super::store::{AdaptiveStore, SessionValues, StateDelta, StateRow};
use super::{FLUSH_INTERVAL, MAX_AGGREGATED_KEYS};
use crate::adaptive_classification::config::{
    AdaptiveRouterConfig, AdaptiveRouterPreferences, AdaptiveRouterWeights,
};
use crate::adaptive_classification::request_type::RequestType;
use crate::adaptive_feedback::snapshot::PersistableSessionSnapshot;
use crate::adaptive_selection::SnapshotCell;
use crate::bandit_math::error::BanditMathError;
use crate::bandit_math::sampler::{QualitySampler, ScriptedSampler};
use crate::bandit_math::{BanditCell, initial_cell};

const ROUTER: &str = "probe";

fn run<F>(future: F)
where
    F: Future<Output = ()>,
{
    let runtime = Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(future);
}

#[derive(Clone, Copy, Debug, Error)]
#[error("the adaptive store refused the write")]
struct Refused;

#[derive(Default)]
struct FakeDb {
    states: BTreeMap<(RequestType, String), (f64, f64, i32)>,
    sessions: BTreeMap<SessionKey, SessionValues>,
    rows: Vec<StateRow>,
    state_calls: Vec<(StateKey, StateDelta)>,
    session_calls: Vec<(SessionKey, SessionValues)>,
    finds: usize,
}

struct FakeStore {
    db: Mutex<FakeDb>,
    fail_state_models: BTreeSet<String>,
    fail_find: bool,
    blocking: Option<Arc<Notify>>,
}

impl FakeStore {
    fn store(
        fail_state_models: BTreeSet<String>,
        fail_find: bool,
        blocking: Option<Arc<Notify>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            db: Mutex::new(FakeDb::default()),
            fail_state_models,
            fail_find,
            blocking,
        })
    }

    fn new() -> Arc<Self> {
        Self::store(BTreeSet::new(), false, None)
    }

    fn failing(models: &[&str]) -> Arc<Self> {
        let failed = models.iter().map(|model| (*model).to_owned()).collect();
        Self::store(failed, false, None)
    }

    fn failing_find() -> Arc<Self> {
        Self::store(BTreeSet::new(), true, None)
    }

    fn with_rows(rows: Vec<StateRow>) -> Arc<Self> {
        let store = Self::new();
        store.db().rows = rows;
        store
    }

    fn blocking() -> Arc<Self> {
        Self::store(BTreeSet::new(), false, Some(Arc::new(Notify::new())))
    }

    fn db(&self) -> MutexGuard<'_, FakeDb> {
        self.db.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl AdaptiveStore for FakeStore {
    type Error = Refused;

    async fn find_state_rows(&self, _router_name: &str) -> Result<Vec<StateRow>, Refused> {
        let mut db = self.db();
        db.finds = db.finds.saturating_add(1);
        let rows = db.rows.clone();
        drop(db);
        if self.fail_find {
            return Err(Refused);
        }
        Ok(rows)
    }

    async fn increment_state(&self, key: &StateKey, delta: StateDelta) -> Result<(), Refused> {
        self.db().state_calls.push((key.clone(), delta));
        if let Some(notify) = self.blocking.as_ref() {
            notify.notified().await;
            return Err(Refused);
        }
        if self.fail_state_models.contains(&key.model_name) {
            return Err(Refused);
        }
        let mut db = self.db();
        let entry = db
            .states
            .entry((key.request_type, key.model_name.clone()))
            .or_insert((0.0_f64, 0.0_f64, 0_i32));
        // float_arithmetic is denied; multiplying by one is exact, so the fused step adds the delta
        entry.0 = entry.0.mul_add(1.0_f64, delta.cell.alpha);
        entry.1 = entry.1.mul_add(1.0_f64, delta.cell.beta);
        entry.2 = entry.2.saturating_add(delta.samples);
        drop(db);
        Ok(())
    }

    async fn upsert_session(
        &self,
        key: &SessionKey,
        values: &SessionValues,
    ) -> Result<(), Refused> {
        self.db().session_calls.push((key.clone(), values.clone()));
        if let Some(notify) = self.blocking.as_ref() {
            notify.notified().await;
            return Err(Refused);
        }
        let mut db = self.db();
        db.sessions.insert(key.clone(), values.clone());
        drop(db);
        Ok(())
    }
}

fn parts(models: &[&str], samples: &[f64]) -> AdaptivePersistenceParts {
    let mut preferences = IndexMap::new();
    for model in models {
        preferences.insert(
            (*model).to_owned(),
            AdaptiveRouterPreferences {
                quality_tier: 2,
                strengths: Vec::new(),
            },
        );
    }
    AdaptivePersistenceParts {
        router_name: ROUTER.to_owned(),
        config: AdaptiveRouterConfig {
            available_models: models.iter().map(|model| (*model).to_owned()).collect(),
            weights: AdaptiveRouterWeights {
                quality: 0.7,
                economy: 0.3,
            },
        },
        preferences,
        costs: IndexMap::new(),
        sampler: QualitySampler::Scripted(Box::new(ScriptedSampler {
            samples: samples.to_vec(),
            position: 0,
        })),
    }
}

fn service(store: &Arc<FakeStore>, models: &[&str]) -> AdaptivePersistence<FakeStore> {
    AdaptivePersistence::new(Arc::clone(store), parts(models, &[])).unwrap()
}

fn scripted(
    store: &Arc<FakeStore>,
    models: &[&str],
    samples: &[f64],
) -> AdaptivePersistence<FakeStore> {
    AdaptivePersistence::new(Arc::clone(store), parts(models, samples)).unwrap()
}

fn prior(request_type: RequestType) -> BanditCell {
    initial_cell(
        &AdaptiveRouterPreferences {
            quality_tier: 2,
            strengths: Vec::new(),
        },
        request_type,
    )
    .unwrap()
}

fn row(request_type: &str, model: &str, alpha: f64, beta: f64) -> StateRow {
    StateRow {
        request_type: request_type.to_owned(),
        model_name: model.to_owned(),
        alpha,
        beta,
    }
}

fn snapshot(session: &str, model: &str, turn_count: i64) -> PersistableSessionSnapshot {
    PersistableSessionSnapshot {
        session_id: session.to_owned(),
        router_name: ROUTER.to_owned(),
        model_name: model.to_owned(),
        classified_type: RequestType::General,
        misalignment_count: 1,
        stagnation_count: 2,
        disengagement_count: 3,
        satisfaction_count: 4,
        failure_count: 5,
        loop_count: 6,
        exhaustion_count: 7,
        turn_count,
        last_processed_turn: turn_count.saturating_sub(1),
        clean_credit_awarded: true,
        terminal_status: Some(429),
    }
}

fn cell_for<'cell>(
    cells: &'cell [SnapshotCell],
    request_type: RequestType,
    model: &str,
) -> &'cell SnapshotCell {
    cells
        .iter()
        .find(|cell| cell.request_type == request_type && cell.model == model)
        .unwrap()
}

// the observed posterior and the cold prior for one cell, so the scenarios compare bits, not text
fn observed_and_cold(
    service: &AdaptivePersistence<FakeStore>,
    request_type: RequestType,
    model: &str,
) -> (SnapshotCell, BanditCell) {
    let cells = cells_snapshot(service);
    let cold = prior(request_type);
    let observed = cell_for(&cells, request_type, model).clone();
    (observed, cold)
}

fn assert_cold(cell: &SnapshotCell, cold: BanditCell) {
    assert_eq!(cell.alpha.to_bits(), cold.alpha.to_bits());
    assert_eq!(cell.beta.to_bits(), cold.beta.to_bits());
}

async fn add_state(service: &AdaptivePersistence<FakeStore>, model: &str) {
    service
        .add_state_delta(RequestType::General, model, 1.0, 0.0)
        .await
        .unwrap();
}

async fn add_session(service: &AdaptivePersistence<FakeStore>, session: &str, turn: i64) {
    service
        .add_session_state(snapshot(session, "fast", turn))
        .await;
}

async fn fill_state_cells(service: &AdaptivePersistence<FakeStore>, count: usize) {
    for index in 0..count {
        add_state(service, &format!("m{index}")).await;
    }
}

#[rstest]
#[case::sums_deltas(sums_deltas_into_one_row)]
#[case::sorts_writes(flushes_state_rows_in_sorted_order)]
#[case::cold_prior(loads_a_persisted_delta_over_the_cold_prior)]
#[case::skips_unknown_rows(skips_unknown_types_and_models)]
#[case::load_idempotent(repeated_reloads_rebuild_identical_state)]
#[case::nonfinite_row(nonfinite_values_fall_back_to_the_baseline)]
#[case::find_failure(reports_a_failed_find_and_keeps_the_prior)]
#[case::session_last_write(session_rows_are_last_write_wins)]
#[case::transcript_fields(session_rows_carry_no_transcript_fields)]
#[case::failed_row(failed_rows_are_discarded_and_not_retried)]
#[case::coalesce_at_cap(an_existing_key_coalesces_at_the_cap)]
#[case::drop_at_cap(overflowing_the_limit_forces_one_early_write)]
#[case::high_water(queue_size_reports_the_high_water_marks)]
#[case::lazy_load(the_flusher_loads_state_before_its_first_flush)]
#[case::shutdown_drain(shutdown_drains_the_pending_batch)]
fn adaptive_persistence_behaviors(#[case] scenario: fn()) {
    scenario();
}

#[rstest]
#[case::cap_boundary(the_cap_holds_exactly_the_limit)]
#[case::text_sort_order(writes_sort_by_request_type_text)]
#[case::nonfinite_delta(nonfinite_deltas_are_refused)]
#[case::nonfinite_row_boundary(infinities_stay_out_of_the_loaded_cells)]
#[case::tie_keeps_first(selection_keeps_the_first_model_on_a_tie)]
#[case::sample_exhausted(selection_reports_exhausted_samples)]
#[case::interval_exact(the_flush_interval_is_ten_seconds)]
#[case::deadline_exact(shutdown_gives_up_after_five_seconds)]
#[case::cancelled_flush(cancelling_the_sync_task_stops_the_flusher)]
#[case::failed_load_not_retried(an_unsuccessful_query_is_never_repeated)]
#[case::session_cap(the_session_cap_coalesces_then_flushes_once)]
#[case::overflow_deadline(the_overflow_flush_respects_the_write_deadline)]
fn adaptive_persistence_boundaries(#[case] scenario: fn()) {
    scenario();
}

fn sums_deltas_into_one_row() {
    run(async {
        let store = FakeStore::new();
        let service = service(&store, &["fast"]);
        service
            .add_state_delta(RequestType::General, "fast", 1.0, 0.0)
            .await
            .unwrap();
        service
            .add_state_delta(RequestType::General, "fast", 0.5, 2.0)
            .await
            .unwrap();
        let flushed = flush(&service, FlushKind::State).await;
        assert_eq!(flushed, 1);
        let db = store.db();
        let (alpha, beta, samples) = db.states[&(RequestType::General, "fast".to_owned())];
        assert_eq!(alpha.to_bits(), 1.5_f64.to_bits());
        assert_eq!(beta.to_bits(), 2.0_f64.to_bits());
        assert_eq!(samples, 2_i32);
        assert_eq!(db.state_calls[0].1.samples, 2_i32);
    });
}

fn flushes_state_rows_in_sorted_order() {
    run(async {
        let store = FakeStore::new();
        let service = service(&store, &["alpha", "beta"]);
        service
            .add_state_delta(RequestType::Writing, "beta", 1.0, 0.0)
            .await
            .unwrap();
        service
            .add_state_delta(RequestType::AnalyticalReasoning, "beta", 1.0, 0.0)
            .await
            .unwrap();
        service
            .add_state_delta(RequestType::CodeGeneration, "alpha", 1.0, 0.0)
            .await
            .unwrap();
        service
            .add_state_delta(RequestType::Writing, "alpha", 1.0, 0.0)
            .await
            .unwrap();
        assert_eq!(flush(&service, FlushKind::State).await, 4);
        let db = store.db();
        let order: Vec<(String, String)> = db
            .state_calls
            .iter()
            .map(|(key, _delta)| (key.request_type.to_string(), key.model_name.clone()))
            .collect();
        drop(db);
        assert_eq!(
            order,
            [
                ("analytical_reasoning".to_owned(), "beta".to_owned()),
                ("code_generation".to_owned(), "alpha".to_owned()),
                ("writing".to_owned(), "alpha".to_owned()),
                ("writing".to_owned(), "beta".to_owned()),
            ]
        );
    });
}

fn loads_a_persisted_delta_over_the_cold_prior() {
    run(async {
        let store = FakeStore::with_rows(vec![row("code_generation", "fast", 1.0, 0.0)]);
        let service = service(&store, &["fast"]);
        let report = load_state_from_db(&service).await;
        assert_eq!(
            report,
            LoadReport {
                loaded: 1,
                failed: false,
            }
        );
        let (loaded, cold) = observed_and_cold(&service, RequestType::CodeGeneration, "fast");
        assert_eq!(
            loaded.alpha.to_bits(),
            cold.alpha.mul_add(1.0_f64, 1.0_f64).to_bits()
        );
        assert_eq!(loaded.beta.to_bits(), cold.beta.to_bits());
        let (general, general_cold) = observed_and_cold(&service, RequestType::General, "fast");
        assert_eq!(general.alpha.to_bits(), general_cold.alpha.to_bits());
    });
}

fn skips_unknown_types_and_models() {
    run(async {
        let store = FakeStore::with_rows(vec![
            row("carrier_pigeon", "fast", 1.0, 1.0),
            row("general", "retired", 1.0, 1.0),
            row("general", "fast", 2.0, 0.0),
        ]);
        let service = service(&store, &["fast"]);
        let report = load_state_from_db(&service).await;
        assert_eq!(report.loaded, 1);
        let cells = cells_snapshot(&service);
        let cold = prior(RequestType::General);
        let loaded = cell_for(&cells, RequestType::General, "fast");
        assert_eq!(
            loaded.alpha.to_bits(),
            cold.alpha.mul_add(1.0_f64, 2.0_f64).to_bits()
        );
    });
}

fn repeated_reloads_rebuild_identical_state() {
    run(async {
        let store = FakeStore::with_rows(vec![row("general", "fast", 2.0, 1.0)]);
        let service = service(&store, &["fast"]);
        let first_report = load_state_from_db(&service).await;
        assert_eq!(first_report.loaded, 1);
        let first = cells_snapshot(&service);
        let second_report = load_state_from_db(&service).await;
        assert_eq!(second_report.loaded, 1);
        let second = cells_snapshot(&service);
        assert_eq!(first, second);
        // both loads apply the same delta to the cold cell, never to the already-loaded one
        let cold = prior(RequestType::General);
        let loaded = cell_for(&second, RequestType::General, "fast");
        assert_eq!(
            loaded.alpha.to_bits(),
            cold.alpha.mul_add(1.0_f64, 2.0_f64).to_bits()
        );
        assert_eq!(
            loaded.beta.to_bits(),
            cold.beta.mul_add(1.0_f64, 1.0_f64).to_bits()
        );
        assert_eq!(store.db().finds, 2);
    });
}

fn nonfinite_values_fall_back_to_the_baseline() {
    run(async {
        let store = FakeStore::with_rows(vec![row("general", "fast", f64::NAN, 0.0)]);
        let service = service(&store, &["fast"]);
        let report = load_state_from_db(&service).await;
        assert_eq!(report.loaded, 0);
        assert!(!report.failed);
        let cells = cells_snapshot(&service);
        let kept = cell_for(&cells, RequestType::General, "fast");
        let cold = prior(RequestType::General);
        assert_eq!(kept.alpha.to_bits(), cold.alpha.to_bits());
        assert_eq!(kept.beta.to_bits(), cold.beta.to_bits());
    });
}

fn reports_a_failed_find_and_keeps_the_prior() {
    run(async {
        let store = FakeStore::failing_find();
        let service = service(&store, &["fast"]);
        let before = cells_snapshot(&service);
        let report = load_state_from_db(&service).await;
        assert_eq!(
            report,
            LoadReport {
                loaded: 0,
                failed: true,
            }
        );
        // the failed query leaves every cell exactly as the cold prior left it
        assert_eq!(cells_snapshot(&service), before);
        assert_eq!(store.db().finds, 1);
    });
}

fn session_rows_are_last_write_wins() {
    run(async {
        let store = FakeStore::new();
        let service = service(&store, &["fast"]);
        service.add_session_state(snapshot("s1", "fast", 1)).await;
        service.add_session_state(snapshot("s1", "fast", 7)).await;
        service.add_session_state(snapshot("s2", "fast", 2)).await;
        assert_eq!(flush(&service, FlushKind::Sessions).await, 2);
        let db = store.db();
        let key = SessionKey::new("s1", ROUTER, "fast");
        assert_eq!(db.sessions[&key].turn_count, 7);
        assert_eq!(db.session_calls.len(), 2);
    });
}

fn session_rows_carry_no_transcript_fields() {
    run(async {
        let store = FakeStore::new();
        let service = service(&store, &["fast"]);
        service.add_session_state(snapshot("s1", "fast", 3)).await;
        assert_eq!(flush(&service, FlushKind::Sessions).await, 1);
        let key = SessionKey::new("s1", ROUTER, "fast");
        let values = store.db().sessions[&key].clone();
        assert_eq!(values.classified_type, RequestType::General);
        assert_eq!(values.misalignment_count, 1);
        assert_eq!(values.exhaustion_count, 7);
        assert_eq!(values.turn_count, 3);
        assert_eq!(values.last_processed_turn, 2);
        assert!(values.clean_credit_awarded);
        assert_eq!(values.terminal_status, Some(429));
    });
}

fn failed_rows_are_discarded_and_not_retried() {
    run(async {
        let store = FakeStore::failing(&["fast"]);
        let service = service(&store, &["fast", "smart"]);
        service
            .add_state_delta(RequestType::General, "fast", 1.0, 0.0)
            .await
            .unwrap();
        service
            .add_state_delta(RequestType::General, "smart", 1.0, 0.0)
            .await
            .unwrap();
        assert_eq!(flush(&service, FlushKind::State).await, 2);
        assert_eq!(service.queue_size().await.state_pending, 0);
        {
            let db = store.db();
            assert_eq!(db.state_calls.len(), 2);
            assert!(
                db.states
                    .contains_key(&(RequestType::General, "smart".to_owned()))
            );
            drop(db)
        };
        assert_eq!(flush(&service, FlushKind::State).await, 0);
        assert_eq!(store.db().state_calls.len(), 2);
    });
}

// the full cap keeps an existing key and flushes once for a new one, for either aggregator
fn cap_coalesces_an_existing_key(kind: FlushKind) {
    run(async {
        let store = FakeStore::new();
        let service = service(&store, &["fast"]);
        match kind {
            FlushKind::State => {
                fill_state_cells(&service, MAX_AGGREGATED_KEYS).await;
                add_state(&service, "m0").await;
                assert_eq!(flush(&service, FlushKind::State).await, MAX_AGGREGATED_KEYS);
                let db = store.db();
                let (alpha, _beta, samples) = db.states[&(RequestType::General, "m0".to_owned())];
                assert_eq!(alpha.to_bits(), 2.0_f64.to_bits());
                assert_eq!(samples, 2_i32);
                assert_eq!(db.state_calls.len(), MAX_AGGREGATED_KEYS);
            }
            FlushKind::Sessions => {
                for index in 0..MAX_AGGREGATED_KEYS {
                    let session = format!("s{index}");
                    add_session(&service, &session, 1).await;
                }
                let full = service.queue_size().await;
                assert_eq!(full.session_pending, MAX_AGGREGATED_KEYS);
                assert_eq!(full.max_session_seen, MAX_AGGREGATED_KEYS);
                add_session(&service, "s0", 9).await;
                assert_eq!(store.db().session_calls.len(), 0);
                add_session(&service, "overflow", 1).await;
                assert_eq!(store.db().session_calls.len(), MAX_AGGREGATED_KEYS);
                let s0 = SessionKey::new("s0", ROUTER, "fast");
                assert_eq!(store.db().sessions[&s0].turn_count, 9);
                let overflow = SessionKey::new("overflow", ROUTER, "fast");
                assert!(!store.db().sessions.contains_key(&overflow));
                assert_eq!(service.queue_size().await.session_pending, 0);
            }
        }
    });
}

fn an_existing_key_coalesces_at_the_cap() {
    cap_coalesces_an_existing_key(FlushKind::State);
}

fn overflowing_the_limit_forces_one_early_write() {
    run(async {
        let store = FakeStore::new();
        let service = service(&store, &["fast"]);
        fill_state_cells(&service, MAX_AGGREGATED_KEYS).await;
        service
            .add_state_delta(RequestType::General, "overflow", 1.0, 0.0)
            .await
            .unwrap();
        let size = service.queue_size().await;
        assert_eq!(size.state_pending, 0);
        assert_eq!(size.max_state_seen, MAX_AGGREGATED_KEYS);
        let db = store.db();
        assert_eq!(db.state_calls.len(), MAX_AGGREGATED_KEYS);
        assert!(
            !db.states
                .contains_key(&(RequestType::General, "overflow".to_owned()))
        );
        drop(db);
    });
}

fn queue_size_reports_the_high_water_marks() {
    run(async {
        let store = FakeStore::new();
        let service = service(&store, &["fast"]);
        assert_eq!(
            service.queue_size().await,
            QueueSize {
                state_pending: 0,
                session_pending: 0,
                max_state_seen: 0,
                max_session_seen: 0,
            }
        );
        service
            .add_state_delta(RequestType::General, "fast", 1.0, 0.0)
            .await
            .unwrap();
        service.add_session_state(snapshot("s1", "fast", 1)).await;
        let size = service.queue_size().await;
        assert_eq!(size.state_pending, 1);
        assert_eq!(size.session_pending, 1);
        assert_eq!(size.max_state_seen, 1);
        assert_eq!(size.max_session_seen, 1);
        assert_eq!(flush(&service, FlushKind::State).await, 1);
        let after = service.queue_size().await;
        assert_eq!(after.state_pending, 0);
        assert_eq!(after.max_state_seen, 1);
    });
}

fn shutdown_drains_the_pending_batch() {
    run(async {
        let store = FakeStore::new();
        let service = Arc::new(service(&store, &["fast"]));
        service
            .add_state_delta(RequestType::General, "fast", 1.0, 0.0)
            .await
            .unwrap();
        service.add_session_state(snapshot("s1", "fast", 1)).await;
        start(&service);
        shutdown(&service).await;
        let db = store.db();
        assert_eq!(db.state_calls.len(), 1);
        assert_eq!(db.session_calls.len(), 1);
        assert!(
            db.states
                .contains_key(&(RequestType::General, "fast".to_owned()))
        );
        drop(db);
    });
}

fn the_cap_holds_exactly_the_limit() {
    run(async {
        let store = FakeStore::new();
        let service = service(&store, &["fast"]);
        for index in 0..MAX_AGGREGATED_KEYS.saturating_sub(1) {
            let model = format!("m{index}");
            service
                .add_state_delta(RequestType::General, &model, 1.0, 0.0)
                .await
                .unwrap();
        }
        let under = service.queue_size().await;
        assert_eq!(under.state_pending, MAX_AGGREGATED_KEYS.saturating_sub(1));
        service
            .add_state_delta(RequestType::General, "last", 1.0, 0.0)
            .await
            .unwrap();
        let at = service.queue_size().await;
        assert_eq!(at.state_pending, MAX_AGGREGATED_KEYS);
        assert_eq!(store.db().state_calls.len(), 0);
    });
}

fn writes_sort_by_request_type_text() {
    run(async {
        let store = FakeStore::new();
        let service = service(&store, &["fast"]);
        for request_type in [
            RequestType::Writing,
            RequestType::TechnicalDesign,
            RequestType::General,
            RequestType::FactualLookup,
            RequestType::CodeUnderstanding,
            RequestType::CodeGeneration,
            RequestType::AnalyticalReasoning,
        ] {
            service
                .add_state_delta(request_type, "fast", 1.0, 0.0)
                .await
                .unwrap();
        }
        assert_eq!(flush(&service, FlushKind::State).await, 7);
        let db = store.db();
        let order: Vec<String> = db
            .state_calls
            .iter()
            .map(|(key, _delta)| key.request_type.to_string())
            .collect();
        drop(db);
        assert_eq!(
            order,
            [
                "analytical_reasoning",
                "code_generation",
                "code_understanding",
                "factual_lookup",
                "general",
                "technical_design",
                "writing",
            ]
        );
    });
}

fn nonfinite_deltas_are_refused() {
    run(async {
        let store = FakeStore::new();
        let service = service(&store, &["fast"]);
        let alpha_error = service
            .add_state_delta(RequestType::General, "fast", f64::NAN, 0.0)
            .await
            .unwrap_err();
        assert!(matches!(
            alpha_error,
            AdaptivePersistenceError::Bandit(BanditMathError::NonFinite { field: "alpha" })
        ));
        let beta_error = service
            .add_state_delta(RequestType::General, "fast", 1.0, f64::INFINITY)
            .await
            .unwrap_err();
        assert!(matches!(
            beta_error,
            AdaptivePersistenceError::Bandit(BanditMathError::NonFinite { field: "beta" })
        ));
        assert_eq!(service.queue_size().await.state_pending, 0);
    });
}

fn infinities_stay_out_of_the_loaded_cells() {
    run(async {
        let store = FakeStore::with_rows(vec![
            row("general", "fast", f64::INFINITY, 1.0),
            row("writing", "fast", 1.0, 0.0),
        ]);
        let service = service(&store, &["fast"]);
        let report = load_state_from_db(&service).await;
        assert_eq!(report.loaded, 1);
        let (kept, cold) = observed_and_cold(&service, RequestType::General, "fast");
        assert_cold(&kept, cold);
        let (writing, writing_cold) = observed_and_cold(&service, RequestType::Writing, "fast");
        assert_eq!(
            writing.alpha.to_bits(),
            writing_cold.alpha.mul_add(1.0_f64, 1.0_f64).to_bits()
        );
    });
}

fn selection_keeps_the_first_model_on_a_tie() {
    run(async {
        let store = FakeStore::new();
        let service = scripted(&store, &["fast", "smart"], &[0.4_f64, 0.4_f64]);
        assert_eq!(
            pick_model(&service, RequestType::General).unwrap(),
            "fast".to_owned()
        );
    });
}

fn selection_reports_exhausted_samples() {
    run(async {
        let store = FakeStore::new();
        let service = scripted(&store, &["fast", "smart"], &[0.4_f64]);
        let error = pick_model(&service, RequestType::General).unwrap_err();
        assert!(matches!(
            error,
            AdaptivePersistenceError::Bandit(BanditMathError::SamplesExhausted)
        ));
    });
}

fn the_flush_interval_is_ten_seconds() {
    run(async {
        assert_eq!(FLUSH_INTERVAL, Duration::from_secs(10));
        let store = FakeStore::new();
        let service = Arc::new(service(&store, &["fast"]));
        service
            .add_state_delta(RequestType::General, "fast", 1.0, 0.0)
            .await
            .unwrap();
        start(&service);
        yield_now().await;
        advance(Duration::from_millis(9_999)).await;
        yield_now().await;
        assert_eq!(store.db().state_calls.len(), 0);
        advance(Duration::from_millis(1)).await;
        yield_now().await;
        yield_now().await;
        assert_eq!(store.db().state_calls.len(), 1);
        cancel_sync_task(&service);
    });
}

fn shutdown_gives_up_after_five_seconds() {
    run(async {
        let store = FakeStore::blocking();
        let service = Arc::new(service(&store, &["fast"]));
        service
            .add_state_delta(RequestType::General, "fast", 1.0, 0.0)
            .await
            .unwrap();
        let began = Instant::now();
        shutdown(&service).await;
        assert_eq!(began.elapsed(), CACHE_WRITE_FLUSH_TIMEOUT);
        assert_eq!(service.queue_size().await.state_pending, 0);
        assert_eq!(store.db().state_calls.len(), 1);
    });
}

fn cancelling_the_sync_task_stops_the_flusher() {
    run(async {
        let store = FakeStore::new();
        let service = Arc::new(service(&store, &["fast"]));
        start(&service);
        yield_now().await;
        cancel_sync_task(&service);
        service
            .add_state_delta(RequestType::General, "fast", 1.0, 0.0)
            .await
            .unwrap();
        advance(FLUSH_INTERVAL).await;
        yield_now().await;
        yield_now().await;
        assert_eq!(store.db().state_calls.len(), 0);
        assert_eq!(service.queue_size().await.state_pending, 1);
    });
}

fn an_unsuccessful_query_is_never_repeated() {
    run(async {
        let store = FakeStore::failing_find();
        let service = Arc::new(service(&store, &["fast"]));
        assert_eq!(
            load_state_from_db(&service).await,
            LoadReport {
                loaded: 0,
                failed: true,
            }
        );
        start(&service);
        yield_now().await;
        advance(FLUSH_INTERVAL).await;
        yield_now().await;
        yield_now().await;
        cancel_sync_task(&service);
        assert_eq!(store.db().finds, 1);
    });
}

fn the_flusher_loads_state_before_its_first_flush() {
    run(async {
        let store = FakeStore::with_rows(vec![row("general", "fast", 2.0, 1.0)]);
        let service = Arc::new(service(&store, &["fast"]));
        service
            .add_state_delta(RequestType::General, "fast", 1.0, 0.0)
            .await
            .unwrap();
        start(&service);
        yield_now().await;
        advance(FLUSH_INTERVAL).await;
        for _round in 0_i32..4_i32 {
            yield_now().await;
        }
        cancel_sync_task(&service);
        assert_eq!(store.db().finds, 1);
        assert_eq!(store.db().state_calls.len(), 1);
        let (loaded, cold) = observed_and_cold(&service, RequestType::General, "fast");
        assert_eq!(
            loaded.alpha.to_bits(),
            cold.alpha.mul_add(1.0_f64, 2.0_f64).to_bits()
        );
    });
}

fn the_session_cap_coalesces_then_flushes_once() {
    cap_coalesces_an_existing_key(FlushKind::Sessions);
}

fn the_overflow_flush_respects_the_write_deadline() {
    run(async {
        let store = FakeStore::blocking();
        let service = service(&store, &["fast"]);
        fill_state_cells(&service, MAX_AGGREGATED_KEYS).await;
        let state_started = Instant::now();
        service
            .add_state_delta(RequestType::General, "overflow", 1.0, 0.0)
            .await
            .unwrap();
        let state_waited = state_started.elapsed();
        let state_queue = service.queue_size().await;
        assert_eq!(state_queue.state_pending, 0);
        assert_eq!(state_waited, CACHE_WRITE_FLUSH_TIMEOUT);
        assert!(store.db().states.is_empty());
        for index in 0..MAX_AGGREGATED_KEYS {
            let session = format!("s{index}");
            service
                .add_session_state(snapshot(&session, "fast", 1))
                .await;
        }
        let session_started = Instant::now();
        service
            .add_session_state(snapshot("overflow", "fast", 1))
            .await;
        let session_waited = session_started.elapsed();
        let session_queue = service.queue_size().await;
        assert_eq!(session_queue.session_pending, 0);
        assert_eq!(session_waited, CACHE_WRITE_FLUSH_TIMEOUT);
        assert_eq!(store.db().session_calls.len(), 1);
    });
}
