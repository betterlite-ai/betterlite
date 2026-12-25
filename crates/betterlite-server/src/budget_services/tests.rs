#![cfg(test)]

pub(crate) mod support;

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::mem::take;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_auth::budget_counter::CounterEntityType;
use betterlite_auth::model_budget_values::spend_reads::CachedSpend;
use betterlite_auth::reservation_settlement::adjust::AdjustmentMode;
use betterlite_auth::reservation_settlement::entry::ReservationEntry;
use betterlite_auth::reservation_settlement::error::SettlementError;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::reservation_settlement::reconcile::ReservationFinality;
use betterlite_auth::spend_writes::error::{LayersError, SpendWriteError};
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::BudgetExceededDetails;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::Registration;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_models::decisions::Json;
use betterlite_redis::cache_primitives::decode::CachedValue;
use betterlite_redis_fixture::server::RedisFixture;
use betterlite_router::budget_increment::queue::QueuedIncrement;
use betterlite_router::budget_increment::window::WindowCache as _;
use rust_decimal::Decimal;
use serde_json::Number;
use tracing::field::{Field, Visit};
use tracing::subscriber::with_default;
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};

use self::support::{
    CAP_THREE, CAP_TWO, END_USER_ID, FALLBACK_CAPS, FALLBACK_MODEL, FakeRows, KEY_TOKEN, MODEL,
    OTHER_MODEL, TEAM_ID, USER_ID, ZERO_CAP, batch_event, budget_map, budget_metadata, cache,
    capped_auth, charged_services, counter, disabled_services, event, fallback_auth, key_spend_key,
    limiter_parts, logged_response, redis_cache, redis_number, seed_spend, services, zero_auth,
};
use super::BudgetServices;
use super::cache::values::{spend_from_cached_value, spend_from_json};
use super::cache::windows::SpendWindows;
use super::error::BudgetServicesError;
use super::model_budget::callback::CALLBACK_NAME;
use super::production::counter_cache;

const COUNTER: &str = "spend:user:u1";
const NO_BACKEND_WARNING: &str =
    "budget reservation is on but no database is configured, so no request reserves budget";

#[derive(Debug)]
struct CapturedEvent {
    level: Level,
    message: String,
}

#[derive(Clone, Default)]
struct Events(Arc<Mutex<Vec<CapturedEvent>>>);

impl Events {
    fn recorded(&self) -> Vec<CapturedEvent> {
        take(&mut *self.0.lock().unwrap())
    }
}

#[derive(Default)]
struct EventMessage(String);

impl Visit for EventMessage {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl<Inner: Subscriber> Layer<Inner> for Events {
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, Inner>) {
        let mut message = EventMessage::default();
        event.record(&mut message);
        self.0.lock().unwrap().push(CapturedEvent {
            level: *event.metadata().level(),
            message: message.0,
        });
    }
}

fn captured_log<T, F>(run: F) -> (T, Vec<CapturedEvent>)
where
    F: FnOnce() -> T,
{
    let events = Events::default();
    let subscriber = tracing_subscriber::registry().with(events.clone());
    let output = with_default(subscriber, run);
    (output, events.recorded())
}

fn reserved(counter_key: &str, amount: i32) -> ReservationHandle {
    let entry = ReservationEntry {
        counter_key: Some(counter_key.to_owned()),
        entity_type: CounterEntityType::User,
        entity_id: USER_ID.to_owned(),
        reserved_cost: Some(Decimal::from(amount)),
        applied_adjustment: Decimal::ZERO,
    };
    ReservationHandle::new(Decimal::from(amount), vec![entry], Decimal::ZERO)
}

fn exceeded(error: ErrorClass) -> Box<BudgetExceededDetails> {
    let ErrorClass::BudgetExceeded(details) = error else {
        panic!("expected a budget refusal, got {error:?}");
    };
    details
}

#[tokio::test]
async fn the_callback_charge_reaches_the_key_and_user_ports() {
    let services = charged_services().await;

    let auth = capped_auth();
    let key = exceeded(
        services
            .key_limiter()
            .is_key_within_model_budget(&auth, MODEL)
            .await
            .unwrap_err(),
    );
    assert_eq!(key.entity_type.as_deref(), Some("key"));
    assert_eq!(key.entity_id.as_deref(), Some(KEY_TOKEN));
    assert_eq!(key.current_cost, Decimal::from(3_i32));
    assert_eq!(key.max_budget, Decimal::from(2_i32));
    assert_eq!(key.status_code, 422_u16);

    let user = exceeded(
        services
            .user_limiter()
            .is_user_within_model_budget(USER_ID, &budget_map(CAP_TWO), MODEL)
            .await
            .unwrap_err(),
    );
    assert_eq!(user.entity_type.as_deref(), Some("user"));
    assert_eq!(user.entity_id.as_deref(), Some(USER_ID));
    assert_eq!(user.current_cost, Decimal::from(3_i32));
}

#[tokio::test]
async fn the_callback_charge_reaches_the_team_and_end_user_ports() {
    let services = charged_services().await;

    let end_user = exceeded(
        services
            .end_user_limiter()
            .is_end_user_within_model_budget(END_USER_ID, &budget_map(CAP_TWO), MODEL)
            .await
            .unwrap_err(),
    );
    assert_eq!(end_user.entity_type.as_deref(), Some("end_user"));
    assert_eq!(end_user.entity_id.as_deref(), Some(END_USER_ID));

    let team = exceeded(
        services
            .team_limiter()
            .is_team_within_model_budget(TEAM_ID, &budget_map(CAP_THREE), None, MODEL)
            .await
            .unwrap_err(),
    );
    assert_eq!(team.entity_type.as_deref(), Some("team"));
    assert_eq!(team.entity_id.as_deref(), Some(TEAM_ID));
    assert_eq!(team.current_cost, Decimal::from(4_i32));
    assert_eq!(team.max_budget, Decimal::from(3_i32));
}

#[tokio::test]
async fn a_model_outside_the_budget_map_is_allowed_by_every_port() {
    let cache = cache();
    let services = services(&cache, true);
    let auth = zero_auth();
    let zero = budget_map(ZERO_CAP);
    assert!(
        services
            .key_limiter()
            .is_key_within_model_budget(&auth, OTHER_MODEL)
            .await
            .unwrap()
    );
    assert!(
        services
            .user_limiter()
            .is_user_within_model_budget(USER_ID, &zero, OTHER_MODEL)
            .await
            .unwrap()
    );
    assert!(
        services
            .team_limiter()
            .is_team_within_model_budget(TEAM_ID, &zero, None, OTHER_MODEL)
            .await
            .unwrap()
    );
    assert!(
        services
            .end_user_limiter()
            .is_end_user_within_model_budget(END_USER_ID, &zero, OTHER_MODEL)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn the_zero_cap_refusal_is_returned_unchanged() {
    let cache = cache();
    let services = services(&cache, true);
    let auth = zero_auth();
    let zero = budget_map(ZERO_CAP);

    let key = exceeded(
        services
            .key_limiter()
            .is_key_within_model_budget(&auth, MODEL)
            .await
            .unwrap_err(),
    );
    assert_eq!(key.current_cost, Decimal::ZERO);
    assert_eq!(key.max_budget, Decimal::ZERO);
    assert_eq!(key.status_code, 422_u16);

    let user = exceeded(
        services
            .user_limiter()
            .is_user_within_model_budget(USER_ID, &zero, MODEL)
            .await
            .unwrap_err(),
    );
    assert_eq!(user.max_budget, Decimal::ZERO);

    let team = exceeded(
        services
            .team_limiter()
            .is_team_within_model_budget(TEAM_ID, &zero, None, MODEL)
            .await
            .unwrap_err(),
    );
    assert_eq!(team.max_budget, Decimal::ZERO);

    let end_user = exceeded(
        services
            .end_user_limiter()
            .is_end_user_within_model_budget(END_USER_ID, &zero, MODEL)
            .await
            .unwrap_err(),
    );
    assert_eq!(end_user.max_budget, Decimal::ZERO);
}

#[tokio::test]
async fn a_key_cap_suppresses_the_team_budget() {
    let cache = cache();
    let services = services(&cache, true);
    let zero = budget_map(ZERO_CAP);
    assert!(
        services
            .team_limiter()
            .is_team_within_model_budget(TEAM_ID, &zero, Some(&zero), MODEL)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn the_fallback_port_reads_the_chain_off_the_key() {
    let cache = cache();
    let services = services(&cache, true);
    let auth = fallback_auth();
    let metadata = budget_metadata(Some(FALLBACK_CAPS), None, None, None);
    services
        .callback()
        .async_log_success_event(event(metadata, Some(MODEL), "3", None))
        .await
        .unwrap();
    let chosen = services
        .key_limiter()
        .fallback_model_within_budget(&auth, MODEL)
        .await
        .unwrap();
    assert_eq!(chosen.as_deref(), Some(FALLBACK_MODEL));
}

#[tokio::test]
async fn a_redacted_batch_retrieval_charges_the_batch_once() {
    let cache = cache();
    let services = services(&cache, true);
    let metadata = budget_metadata(Some(CAP_TWO), None, None, None);
    let redacted = batch_event(
        metadata.clone(),
        "batch-1",
        Some(logged_response("chatcmpl-redacted-a")),
    );
    let redacted_again = batch_event(
        metadata.clone(),
        "batch-1",
        Some(logged_response("chatcmpl-redacted-b")),
    );
    let excluded = batch_event(metadata, "batch-1", None);
    let callback = services.callback();
    callback.async_log_success_event(redacted).await.unwrap();
    callback
        .async_log_success_event(redacted_again)
        .await
        .unwrap();
    callback.async_log_success_event(excluded).await.unwrap();
    assert_eq!(
        counter(&cache, &key_spend_key(MODEL)).await,
        Some(Decimal::ONE)
    );
}

#[tokio::test]
async fn the_spend_increment_keeps_the_decimal_exact() {
    let cache = cache();
    let services = services(&cache, true);
    let metadata = budget_metadata(Some(CAP_TWO), None, None, None);
    // a spend written before the text representation, as a float, still reads back exactly
    seed_spend(&cache, &key_spend_key(MODEL), 0.0_f64);
    let callback = services.callback();
    callback
        .async_log_success_event(event(metadata.clone(), Some(MODEL), "0.1", None))
        .await
        .unwrap();
    callback
        .async_log_success_event(event(metadata, Some(MODEL), "0.2", None))
        .await
        .unwrap();
    assert_eq!(
        counter(&cache, &key_spend_key(MODEL)).await,
        Some(Decimal::new(3, 1))
    );
}

#[tokio::test]
async fn reservations_enabled_without_a_backend_builds_and_settles_nothing() {
    let cache = cache();
    let seeded = "spend:user:seeded";
    seed_spend(&cache, seeded, 5.0_f64);
    let (services, events) = captured_log(|| {
        BudgetServices::new::<_, FakeRows>(Arc::clone(&cache), None, limiter_parts(), true)
            .expect("the budget services should build without a settlement backend")
    });
    let warning_levels: Vec<Level> = events
        .iter()
        .filter(|event| event.message.contains(NO_BACKEND_WARNING))
        .map(|event| event.level)
        .collect();
    assert_eq!(warning_levels, [Level::WARN]);
    let counters = services
        .spend_counters()
        .expect("the limiter cache reader is present without settlement");
    let spend = counters
        .reader
        .read_spend(seeded, Decimal::ZERO, Decimal::MAX)
        .await
        .unwrap();
    assert_eq!(spend, Decimal::from(5_i32));
    let refused = counters
        .writer
        .add_spend(COUNTER, Decimal::ONE)
        .await
        .unwrap_err();
    assert!(matches!(
        refused,
        SpendWriteError::Layers(LayersError::Unavailable)
    ));
    let handle = reserved(COUNTER, 5);
    let released = services.settlement().release(&handle).await.unwrap_err();
    assert!(matches!(
        released,
        SettlementError::Write(SpendWriteError::Layers(LayersError::Unavailable))
    ));
    assert!(!handle.0.lock().unwrap().finalized);
    assert_eq!(counter(&cache, COUNTER).await, None);
}

#[test]
fn disabled_reservations_without_a_backend_logs_no_warning() {
    let (built, events) = captured_log(|| {
        BudgetServices::new::<_, FakeRows>(cache(), None, limiter_parts(), false)
            .expect("the disabled budget services should build")
    });
    assert!(
        built.spend_counters().is_some(),
        "the reader is present without settlement"
    );
    assert!(events.is_empty(), "{events:?}");
}

#[test]
fn reservations_enabled_with_a_backend_logs_no_warning() {
    let (built, events) = captured_log(|| services(&cache(), true));
    assert!(
        built.spend_counters().is_some(),
        "the settlement backend keeps the spend counters"
    );
    assert!(events.is_empty(), "{events:?}");
}

#[test]
fn a_broken_spend_cache_fails_the_build_with_the_cache_variant() {
    let cache = counter_cache(Arc::new(|| f64::NAN)).expect("the broken spend cache");
    let error = BudgetServices::new::<_, FakeRows>(cache, None, limiter_parts(), false)
        .err()
        .expect("the broken spend cache should fail the build");
    assert!(matches!(error, BudgetServicesError::Cache(_)));
}

#[test]
fn registration_adds_the_limiter_once_to_the_callback_list() {
    let cache = cache();
    let services = services(&cache, true);
    let mut registry = CallbackRegistry::new(100);
    assert_eq!(services.register(&mut registry), Registration::Registered);
    assert_eq!(
        services.register(&mut registry),
        Registration::AlreadyRegistered
    );
    let identities = registry.list_identities(CallbackList::Callbacks);
    assert_eq!(identities.len(), 1_usize);
    assert_eq!(identities[0_usize].class_name, CALLBACK_NAME);
}

#[tokio::test]
async fn disabled_reservations_without_a_backend_refuse_a_supplied_reservation() {
    let cache = cache();
    let services = disabled_services(&cache);
    let counters = services
        .spend_counters()
        .expect("the limiter cache reader is present without settlement");
    // the reader answers from the limiter's own cache, on a key of its own so the refused writes stay visible below
    let seeded = "spend:user:seeded";
    seed_spend(&cache, seeded, 5.0_f64);
    let spend = counters
        .reader
        .read_spend(seeded, Decimal::ZERO, Decimal::MAX)
        .await
        .unwrap();
    assert_eq!(spend, Decimal::from(5_i32));
    let refused = counters
        .writer
        .add_spend(COUNTER, Decimal::ONE)
        .await
        .unwrap_err();
    assert!(matches!(
        refused,
        SpendWriteError::Layers(LayersError::Unavailable)
    ));
    let handle = reserved(COUNTER, 5);

    let released = services.settlement().release(&handle).await.unwrap_err();
    assert!(matches!(
        released,
        SettlementError::Write(SpendWriteError::Layers(LayersError::Unavailable))
    ));
    assert!(!handle.0.lock().unwrap().finalized);
    // a reservation with an entry but no reserved cost still pins a counter
    let unpriced = reserved(COUNTER, 0);
    let invalidated = services
        .settlement()
        .invalidate(&unpriced)
        .await
        .unwrap_err();
    assert!(matches!(
        invalidated,
        SettlementError::Write(SpendWriteError::Layers(LayersError::Unavailable))
    ));
    assert_eq!(counter(&cache, COUNTER).await, None);
}

#[tokio::test]
async fn disabled_reservations_without_a_backend_refuse_the_reconcile_and_the_releaser() {
    let cache = cache();
    let services = disabled_services(&cache);
    let unpriced = reserved(COUNTER, 0);
    let reconciled = services
        .settlement()
        .reconcile(
            &unpriced,
            Decimal::from(2_i32),
            ReservationFinality::Finalize,
            AdjustmentMode::Apply,
        )
        .await
        .unwrap_err();
    assert!(matches!(
        reconciled,
        SettlementError::Write(SpendWriteError::Layers(LayersError::Unavailable))
    ));
    let unbound = services.releaser().release(&unpriced).await.unwrap_err();
    assert!(matches!(
        unbound,
        SettlementError::Write(SpendWriteError::Layers(LayersError::Unavailable))
    ));
    assert!(!unpriced.0.lock().unwrap().finalized);
}

#[tokio::test]
async fn disabled_reservations_without_a_backend_refuse_a_finalized_reservation() {
    let cache = cache();
    let services = disabled_services(&cache);
    let settled = reserved(COUNTER, 5);
    settled.0.lock().unwrap().finalized = true;
    let invalidated = services
        .settlement()
        .invalidate(&settled)
        .await
        .unwrap_err();
    assert!(matches!(
        invalidated,
        SettlementError::Write(SpendWriteError::Layers(LayersError::Unavailable))
    ));
    assert!(settled.0.lock().unwrap().finalized);
    assert_eq!(counter(&cache, COUNTER).await, None);
}

#[tokio::test]
async fn disabled_reservations_without_a_backend_pass_an_empty_reservation() {
    let cache = cache();
    let services = disabled_services(&cache);
    let empty = ReservationHandle::new(Decimal::ZERO, Vec::new(), Decimal::ZERO);
    services.settlement().release(&empty).await.unwrap();
    services.settlement().invalidate(&empty).await.unwrap();
    services
        .settlement()
        .reconcile(
            &empty,
            Decimal::ZERO,
            ReservationFinality::Finalize,
            AdjustmentMode::Apply,
        )
        .await
        .unwrap();
    services.releaser().release(&empty).await.unwrap();
}

#[tokio::test]
async fn disabled_reservations_with_a_backend_still_settle_supplied_ones() {
    let cache = cache();
    let services = services(&cache, false);
    assert!(services.spend_counters().is_some());
    let released = reserved(COUNTER, 5);
    seed_spend(&cache, COUNTER, 5.0_f64);
    services.settlement().release(&released).await.unwrap();
    assert_eq!(counter(&cache, COUNTER).await, Some(Decimal::ZERO));
    assert!(released.0.lock().unwrap().finalized);

    // the second reservation adds its reserved cost to the counter before it settles
    seed_spend(&cache, COUNTER, 5.0_f64);
    let reconciled = reserved(COUNTER, 5);
    services
        .settlement()
        .reconcile(
            &reconciled,
            Decimal::from(2_i32),
            ReservationFinality::Finalize,
            AdjustmentMode::Apply,
        )
        .await
        .unwrap();
    assert_eq!(counter(&cache, COUNTER).await, Some(Decimal::from(2_i32)));
    assert!(reconciled.0.lock().unwrap().finalized);
}

#[tokio::test]
async fn settlement_reconcile_sets_the_actual_cost_and_finalizes() {
    let cache = cache();
    let services = services(&cache, true);
    seed_spend(&cache, COUNTER, 5.0_f64);
    let handle = reserved(COUNTER, 5);
    services
        .settlement()
        .reconcile(
            &handle,
            Decimal::from(2_i32),
            ReservationFinality::Finalize,
            AdjustmentMode::Apply,
        )
        .await
        .unwrap();
    assert_eq!(counter(&cache, COUNTER).await, Some(Decimal::from(2_i32)));
    assert!(handle.0.lock().unwrap().finalized);
}

#[tokio::test]
async fn settlement_reconcile_deferred_leaves_the_counter_and_the_record_open() {
    let cache = cache();
    let services = services(&cache, true);
    seed_spend(&cache, COUNTER, 5.0_f64);
    let handle = reserved(COUNTER, 5);
    services
        .settlement()
        .reconcile(
            &handle,
            Decimal::from(2_i32),
            ReservationFinality::LeaveOpen,
            AdjustmentMode::Defer,
        )
        .await
        .unwrap();
    assert_eq!(counter(&cache, COUNTER).await, Some(Decimal::from(5_i32)));
    assert!(!handle.0.lock().unwrap().finalized);
}

#[tokio::test]
async fn settlement_release_settles_the_reservation_to_zero() {
    let cache = cache();
    let services = services(&cache, true);
    seed_spend(&cache, COUNTER, 5.0_f64);
    let handle = reserved(COUNTER, 5);
    services.settlement().release(&handle).await.unwrap();
    assert_eq!(counter(&cache, COUNTER).await, Some(Decimal::ZERO));
    assert!(handle.0.lock().unwrap().finalized);
}

#[tokio::test]
async fn settlement_invalidate_drops_the_counter() {
    let cache = cache();
    let services = services(&cache, true);
    seed_spend(&cache, COUNTER, 5.0_f64);
    let handle = reserved(COUNTER, 5);
    services.settlement().invalidate(&handle).await.unwrap();
    assert_eq!(counter(&cache, COUNTER).await, None);
}

#[tokio::test]
async fn the_releaser_releases_an_unbound_reservation() {
    let cache = cache();
    let services = services(&cache, true);
    seed_spend(&cache, COUNTER, 5.0_f64);
    let handle = reserved(COUNTER, 5);
    services.releaser().release(&handle).await.unwrap();
    assert_eq!(counter(&cache, COUNTER).await, Some(Decimal::ZERO));
    assert!(handle.0.lock().unwrap().finalized);
}

#[tokio::test]
async fn the_releaser_leaves_a_callback_bound_reservation_alone() {
    let cache = cache();
    let services = services(&cache, true);
    seed_spend(&cache, COUNTER, 5.0_f64);
    let handle = reserved(COUNTER, 5);
    handle.0.lock().unwrap().callback_bound = true;
    services.releaser().release(&handle).await.unwrap();
    assert_eq!(counter(&cache, COUNTER).await, Some(Decimal::from(5_i32)));
    assert!(!handle.0.lock().unwrap().finalized);
}

#[tokio::test]
async fn the_spend_counters_read_and_write_through_the_shared_cache() {
    let cache = cache();
    let services = services(&cache, true);
    let counters = services.spend_counters().expect("the spend counters");
    counters
        .writer
        .add_spend(COUNTER, Decimal::from(3_i32))
        .await
        .unwrap();
    let spend = counters
        .reader
        .read_spend(COUNTER, Decimal::ZERO, Decimal::from(10_i32))
        .await
        .unwrap();
    assert_eq!(spend, Decimal::from(3_i32));
}

#[test]
fn cached_values_map_to_the_spend_shapes_the_limiter_reads() {
    assert_eq!(spend_from_json(&Json::Null), None);
    assert_eq!(
        spend_from_json(&Json::Bool(true)),
        Some(CachedSpend::Number(Decimal::ONE))
    );
    assert_eq!(
        spend_from_json(&Json::Number(Number::from(3_i32))),
        Some(CachedSpend::Number(Decimal::from(3_i32)))
    );
    assert_eq!(
        spend_from_json(&Json::Text("2.5".to_owned())),
        Some(CachedSpend::Text("2.5".to_owned()))
    );
    assert_eq!(
        spend_from_json(&Json::List(Vec::new())),
        Some(CachedSpend::Unreadable)
    );
    assert_eq!(spend_from_cached_value(CachedValue::Null), None);
    let marker = CachedValue::Object(BTreeMap::from([(
        "$serde_json::private::Number".to_owned(),
        CachedValue::Text("1.5".to_owned()),
    )]));
    assert_eq!(
        spend_from_cached_value(marker),
        Some(CachedSpend::Number(Decimal::new(15, 1)))
    );
    assert_eq!(
        spend_from_cached_value(CachedValue::Array(Vec::new())),
        Some(CachedSpend::Unreadable)
    );
}

#[tokio::test]
async fn the_window_start_and_the_reset_spend_reach_the_shared_cache() {
    let windows = SpendWindows {
        dual: cache(),
        lock: Mutex::new(()),
    };
    let ttl = Duration::from_secs(60);
    windows
        .write_start_time("window_start", 1_700_000_000.0_f64, ttl)
        .await
        .unwrap();
    windows
        .reset_spend("window_spend", Decimal::new(25, 1), ttl)
        .await
        .unwrap();
    assert_eq!(
        windows.read_start_time("window_start").await.unwrap(),
        Some(1_700_000_000.0_f64)
    );
    assert_eq!(
        windows.dual.async_get_cache("window_spend", true).await,
        Some(Json::Text("2.5".to_owned()))
    );
}

#[tokio::test]
async fn a_redis_reset_stays_readable_to_the_next_increment() {
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let redis = redis_cache(&fixture).await;
    let cache = cache();
    cache.attach_redis_cache(Some(Arc::clone(&redis)), None);
    let windows = SpendWindows {
        dual: Arc::clone(&cache),
        lock: Mutex::new(()),
    };
    let ttl = Duration::from_secs(60);
    windows
        .reset_spend(COUNTER, Decimal::new(25, 1), ttl)
        .await
        .unwrap();
    // redis holds a bare number, so its INCRBYFLOAT accepts the reset value
    assert_eq!(
        redis_number(&redis, COUNTER).await,
        Some(Decimal::new(25, 1))
    );

    let operations = [QueuedIncrement {
        key: COUNTER.to_owned(),
        increment_value: Decimal::new(1, 1),
        ttl,
    }];
    assert!(windows.write_increments(&operations).await);
    assert_eq!(
        redis_number(&redis, COUNTER).await,
        Some(Decimal::new(26, 1))
    );

    // the memory tier keeps the exact decimal text and charges the next cost onto it
    assert_eq!(
        windows
            .increment_spend(COUNTER, Decimal::new(1, 1), ttl)
            .await
            .unwrap(),
        Decimal::new(26, 1)
    );
    assert_eq!(
        windows.dual.async_get_cache(COUNTER, true).await,
        Some(Json::Text("2.6".to_owned()))
    );
}

#[tokio::test]
async fn queued_increments_flush_without_redis() {
    let cache = cache();
    let windows = SpendWindows {
        dual: cache,
        lock: Mutex::new(()),
    };
    let operations = [QueuedIncrement {
        key: COUNTER.to_owned(),
        increment_value: Decimal::ONE,
        ttl: Duration::from_secs(60),
    }];
    assert!(windows.write_increments(&operations).await);
}
