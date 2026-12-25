use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::http::Request;
use betterlite_auth::budget_admission_handoff::Settings;
use betterlite_auth::budget_admission_handoff::reservation::{
    RequestState, ReserveInput, reserve_after_common_checks,
};
use betterlite_auth::budget_counter::{BudgetCounter, CounterEntityType};
use betterlite_auth::reservation_cost::EstimateRequest;
use betterlite_auth::reservation_cost::error::ReservationCostError;
use betterlite_auth::reservation_counters::CounterInput;
use betterlite_auth::reservation_counters::error::ReservationCounterError;
use betterlite_auth::reservation_request::ReservationServices;
use betterlite_auth::reservation_request::ports::{
    ReservationCostSource, ReservationCounterSource,
};
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::reservation_state::RequestReservationBinder;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_logging::reservation_binding::ReservationBinder as _;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_server::auth::auth_request_models::CoreDecoders;
use betterlite_server::budget_services::BudgetServices;
use betterlite_server::budget_services::production::{ProductionBudget, build};
use betterlite_server::budget_services::reservation_ports::RequestCounters;
use betterlite_server::server::inputs::StartupOutputs;
use betterlite_server_base::middleware::budget_release::BudgetReleaseLayer;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use betterlite_server_inference::shadow_evaluation::pipeline::JobSpendReader;
use indexmap::IndexMap;
use rstest::rstest;
use rust_decimal::Decimal;
use tokio_util::task::TaskTracker;
use tower::{Layer as _, ServiceExt as _, service_fn};

const KEY: &str = "sk-b071-unbound";
const COUNTER: &str = "spend:key:b071-unbound";
const MODEL: &str = "gpt-4o-mini";
const ROUTE: &str = "/v1/chat/completions";
// a quarter of the counter's one-dollar cap, so admission reserves the whole estimate
const ESTIMATE: Decimal = Decimal::from_parts(25, 0, 0, false, 2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Ordinary,
    Failed,
    Bound,
}

struct Held {
    counted: Decimal,
    reservation: ReservationHandle,
}

struct Refused {
    counted: Decimal,
}

// the server's auth stage writes the handoff's reservation into the slot the release layer put on the request
struct Stamp(ReservationSlot<ReservationHandle>);

impl RequestState for Stamp {
    fn stamp_budget_reservation(&self, reservation: Option<&ReservationHandle>) {
        if let Some(handle) = reservation {
            self.0.set(handle.clone());
        }
    }
}

// the request's counter list and estimate stay fixed, so the counter engine, the handoff and the release are all production code
struct FixedInputs;

#[async_trait]
impl ReservationCounterSource for FixedInputs {
    async fn counters(
        &self,
        _input: &CounterInput<'_>,
    ) -> Result<Vec<BudgetCounter>, ReservationCounterError> {
        Ok(vec![BudgetCounter {
            counter_key: COUNTER.to_owned(),
            max_budget: Decimal::ONE,
            fallback_spend: Decimal::ZERO,
            entity_type: CounterEntityType::Key,
            entity_id: KEY.to_owned(),
            source_cache_key: None,
            spend_log_entity_id: None,
            window_duration: None,
            window_start: None,
        }])
    }
}

#[async_trait]
impl ReservationCostSource for FixedInputs {
    async fn input_tokens(
        &self,
        _request: &EstimateRequest<'_>,
    ) -> Result<IndexMap<String, usize>, ReservationCostError> {
        Ok(IndexMap::from([(MODEL.to_owned(), 64_usize)]))
    }

    async fn max_cost(
        &self,
        _request: &EstimateRequest<'_>,
        _input_token_counts: Option<&IndexMap<String, usize>>,
    ) -> Result<Option<Decimal>, ReservationCostError> {
        Ok(Some(ESTIMATE))
    }

    async fn input_cost(
        &self,
        _request: &EstimateRequest<'_>,
        _input_token_counts: Option<&IndexMap<String, usize>>,
    ) -> Result<Option<Decimal>, ReservationCostError> {
        Ok(Some(Decimal::ZERO))
    }
}

// B1225's handoff over B8481's counter engine, as the auth stage runs it inside the release layer
async fn reserve(
    slot: Option<ReservationSlot<ReservationHandle>>,
    services: &BudgetServices,
) -> ReservationHandle {
    let stamp = Stamp(slot.unwrap());
    let backend = services.reservations().unwrap();
    let opened = backend.open();
    let counters: &dyn RequestCounters = opened.as_ref();
    let reservation_services = ReservationServices {
        counters: &FixedInputs,
        costs: &FixedInputs,
        admission: counters,
        settlement: counters,
        renewal: None,
        budget_exceeded_status: 422,
        throttle_percentage: None,
    };
    let fields = BTreeMap::from([("token".to_owned(), JsonData::String(KEY.to_owned()))]);
    let mut token = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    let body = JsonObject::from([("model".to_owned(), Json::Text(MODEL.to_owned()))]);
    let input = ReserveInput {
        token: &mut token,
        body: &body,
        route: ROUTE,
        catalog: None,
        decoders: &CoreDecoders,
        team: None,
        user: None,
        end_user_id: None,
        end_user: None,
        tag_names: &[],
        settings: Settings::default(),
        skip_budget_checks: false,
        request: Some(&stamp),
    };
    let reserved = reserve_after_common_checks(input, Some(&reservation_services)).await;
    reserved.unwrap().unwrap()
}

// the counter is read while the handler still holds the request, before the layer can release anything
async fn admitted(
    slot: Option<ReservationSlot<ReservationHandle>>,
    services: &BudgetServices,
    reader: &dyn JobSpendReader,
) -> Held {
    let reservation = reserve(slot, services).await;
    let counted = reader
        .read_spend(COUNTER, Decimal::ZERO, Decimal::ONE)
        .await
        .unwrap();
    Held {
        counted,
        reservation,
    }
}

// the test double handler: it never makes a logged LLM call, and only the bound case binds the reservation as one would
async fn serve(
    slot: Option<ReservationSlot<ReservationHandle>>,
    services: Arc<BudgetServices>,
    reader: Arc<dyn JobSpendReader>,
    outcome: Outcome,
) -> Result<Held, Refused> {
    let held = admitted(slot, &services, reader.as_ref()).await;
    match outcome {
        Outcome::Ordinary => Ok(held),
        Outcome::Failed => Err(Refused {
            counted: held.counted,
        }),
        Outcome::Bound => {
            let binder = RequestReservationBinder {
                reservation: Some(held.reservation.clone()),
            };
            binder.bind(&mut IndexMap::new());
            Ok(held)
        }
    }
}

// B8481's production services over the in-memory spend counter cache; a store without a pool still builds the settlement engine
fn counter_services() -> Arc<BudgetServices> {
    let startup = StartupOutputs::in_memory(&Arc::default()).unwrap();
    build(ProductionBudget {
        db: Some(Arc::new(PostgresStore { pool: None })),
        auth_cache: Arc::clone(&startup.auth_cache),
        catalog: Arc::new(ModelCatalog::default()),
        tasks: TaskTracker::new(),
        reservations_enabled: true,
        spend_counter_cache: Arc::clone(&startup.spend_counter_cache),
    })
    .unwrap()
    .services
}

#[rstest]
#[case::ordinary(Outcome::Ordinary, Decimal::ZERO)]
#[case::error(Outcome::Failed, Decimal::ZERO)]
#[case::callback_bound(Outcome::Bound, ESTIMATE)]
#[tokio::test]
async fn unbound_release_adapters(#[case] outcome: Outcome, #[case] left: Decimal) {
    let services = counter_services();
    let reader = services.spend_counters().unwrap().reader;
    let layer = BudgetReleaseLayer {
        releaser: services.releaser(),
        tasks: TaskTracker::new(),
    };
    let shared = Arc::clone(&services);
    let spend = Arc::clone(&reader);
    let handler = service_fn(move |request: Request<()>| {
        let slot = request
            .extensions()
            .get::<ReservationSlot<ReservationHandle>>()
            .cloned();
        serve(slot, Arc::clone(&shared), Arc::clone(&spend), outcome)
    });
    let answer = layer.layer(handler).oneshot(Request::new(())).await;
    let (held, reservation) = match answer {
        Ok(served) => (served.counted, Some(served.reservation)),
        Err(refused) => (refused.counted, None),
    };
    assert_eq!(held, ESTIMATE);
    // the layer awaits its release before it answers, so the counter already shows what the request left
    let after = reader
        .read_spend(COUNTER, Decimal::ZERO, Decimal::ONE)
        .await
        .unwrap();
    assert_eq!(after, left);
    if let Some(handle) = reservation {
        let state = handle.0.lock().unwrap().clone();
        assert_eq!(
            (state.callback_bound, state.finalized),
            (outcome == Outcome::Bound, outcome == Outcome::Ordinary)
        );
    }
}
