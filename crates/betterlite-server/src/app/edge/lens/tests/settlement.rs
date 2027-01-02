use std::collections::BTreeSet;
use std::future::pending;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::extract::{Extension, State};
use axum::http::{Request, StatusCode};
use axum::middleware::from_fn;
use axum::routing::post;
use betterlite_auth::auth_errors::conversion::budget_details_exception;
use betterlite_auth::budget_counter::{BudgetCounter, CounterEntityType};
use betterlite_auth::reservation_admission::counters::{AdmissionCounters, WindowSeed};
use betterlite_auth::reservation_admission::engine::{self, AdmissionRequest};
use betterlite_auth::reservation_admission::error::AdmissionError;
use betterlite_auth::reservation_settlement::counters::{ScopeHold, SettlementCounters};
use betterlite_auth::reservation_settlement::error::{CounterReadError, SettlementError};
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::reservation_settlement::reconcile::settle_reservation_to;
use betterlite_auth::reservation_settlement::release::release_unbound_reservation;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::spend_counter_batch::batch::PendingSpendIncrement;
use betterlite_auth::spend_writes::error::SpendWriteError;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::spend_metadata::merged_spend_metadata;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_redis::request_batch::lock;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use betterlite_server_base::middleware::budget_release::{BudgetReleaseLayer, ReservationReleaser};
use betterlite_server_mcp::lens_billing::completion::{BillingError, ReserveBudget, complete};
use betterlite_server_mcp::lens_billing::internal_request::{CHAT_PATH, Incoming, MessagePrivacy};
use chrono::Utc;
use opentelemetry::Context;
use rstest::rstest;
use rust_decimal::Decimal;
use tower::ServiceExt as _;

use super::ambient::{KEY_HASH, STAMPED, key, policy_server};
use super::spend::register;
use super::{ANALYSIS, COMPLETION, PEER};
use crate::app::edge::lens::billing;
use crate::app::edge::lens::billing::BudgetRelease;
use crate::app::edge::lens::worker_call::bound_worker_call;
use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::failure_logging::tests::request_state;
use crate::app::inference::success_logging::{SuccessExit, chat_reply};
use crate::auth::auth_identity::StageFailure;
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::spend::callbacks::event::from_logger_event;
use crate::spend::callbacks::logger::CALLBACK_NAME;
use crate::spend::callbacks::reservation::handle_from_metadata;
use crate::state::ServerState;
use crate::virtual_key_auth::ports::InternalAdmission;

pub(super) struct Ledger(pub(super) Mutex<Decimal>);
struct Hold;
impl ScopeHold for Hold {}

#[async_trait]
impl SettlementCounters for Ledger {
    fn enter_counters_batch_scope(
        &self,
        _keys: &BTreeSet<String>,
    ) -> Box<dyn ScopeHold + Send + '_> {
        Box::new(Hold)
    }

    async fn read_cache_value(&self, name: &str) -> Result<Option<Decimal>, CounterReadError> {
        assert_eq!(name, "key:demo");
        Ok(Some(*lock(&self.0)))
    }

    async fn reseed_from_db(&self, _key: &str) -> bool {
        panic!("the reserved counter exists")
    }

    async fn increment_counter(
        &self,
        name: &str,
        increment: Decimal,
    ) -> Result<(), SettlementError> {
        assert_eq!(name, "key:demo");
        let mut amount = lock(&self.0);
        *amount = amount.checked_add(increment).unwrap();
        Ok(())
    }

    async fn increment_pipeline(
        &self,
        pending_spend: &[PendingSpendIncrement],
    ) -> Result<(), SettlementError> {
        for entry in pending_spend {
            self.increment_counter(&entry.counter_key, entry.increment)
                .await?;
        }
        Ok(())
    }

    async fn invalidate(&self, _key: &str) {
        panic!("settlement should succeed")
    }
}

#[async_trait]
impl AdmissionCounters for Ledger {
    async fn seed_source(&self, _key: &str, _source: &str) -> Result<(), SpendWriteError> {
        panic!("this key has no source cache")
    }

    async fn seed_window(&self, _seed: WindowSeed<'_>) -> Result<bool, SpendWriteError> {
        panic!("this is the lifetime counter")
    }

    async fn current_spend(&self, name: &str, _fallback: Decimal) -> Decimal {
        assert_eq!(name, "key:demo");
        *lock(&self.0)
    }

    async fn reserve_pipeline(
        &self,
        entries: &[PendingSpendIncrement],
    ) -> Result<Vec<Option<Decimal>>, SettlementError> {
        self.increment_pipeline(entries).await?;
        Ok(vec![Some(*lock(&self.0))])
    }
}

async fn reserve_key(
    ledger: &Ledger,
    auth: &UserAPIKeyAuth,
    strict: bool,
) -> Result<ReservationHandle, AdmissionError> {
    let identity = "demo";
    let counter = BudgetCounter {
        counter_key: format!("key:{identity}"),
        entity_id: identity.to_owned(),
        entity_type: CounterEntityType::Key,
        max_budget: Decimal::TEN,
        fallback_spend: Decimal::ZERO,
        source_cache_key: None,
        spend_log_entity_id: None,
        window_duration: None,
        window_start: None,
    };
    let request = AdmissionRequest {
        counters: &[counter],
        token: Some(auth),
        reservation_cost: Decimal::new(25, 1),
        fail_closed_budget_enforcement: strict,
        budget_exceeded_status: 422,
        throttle_percentage: None,
    };
    let mut entries = Vec::new();
    let admitted = engine::admit(ledger, &request, &mut entries).await?;
    Ok(ReservationHandle::new(
        admitted.reserved_cost,
        entries,
        Decimal::ZERO,
    ))
}

// Use the same reservation engine and counter as settlement. Only the key lookup and its stamp are fixtures.
#[async_trait]
impl InternalAdmission for Ledger {
    async fn admit(
        &self,
        auth: &mut UserAPIKeyAuth,
        state: &Arc<ServerState>,
        _route: &str,
        _request_data: &JsonObject,
    ) -> Result<Option<UserAPIKeyAuth>, StageFailure> {
        let strict = state
            .config
            .sections
            .current_spend
            .fail_closed_budget_enforcement;
        let handle = match reserve_key(self, auth, strict).await {
            Ok(held) => held,
            Err(AdmissionError::BudgetExceeded { details }) => {
                return Err(StageFailure::AuthAdmission(Box::new(
                    budget_details_exception(&details),
                )));
            }
            Err(
                error @ (AdmissionError::Unavailable { .. }
                | AdmissionError::Overflow
                | AdmissionError::Settlement(_)),
            ) => panic!("unexpected admission error {error}"),
        };
        Context::map_current(|context| {
            context
                .get::<ReservationSlot<ReservationHandle>>()
                .unwrap()
                .set(handle);
        });
        *auth = key(STAMPED);
        Ok(None)
    }
}

#[async_trait]
impl ReservationReleaser for Ledger {
    type Reservation = ReservationHandle;
    type Error = SettlementError;

    async fn release(&self, reservation: &ReservationHandle) -> Result<(), SettlementError> {
        release_unbound_reservation(self, reservation).await;
        Ok(())
    }
}

#[async_trait]
impl CallbackLogger for Ledger {
    fn callback_name(&self) -> &'static str {
        CALLBACK_NAME
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        let call = from_logger_event(&event).unwrap();
        let Some(Json::Object(params)) = call.kwargs.get("litellm_params") else {
            panic!("missing spend callback parameters");
        };
        let metadata = merged_spend_metadata(params).unwrap();
        let handle = handle_from_metadata(&metadata).unwrap();
        {
            let stamp = lock(&handle.0);
            assert!(stamp.callback_bound);
            assert_eq!(stamp.reserved_cost, Decimal::new(25, 1));
            let [entry] = stamp.entries.as_slice() else {
                panic!("expected the original key reservation entry");
            };
            assert_eq!(entry.counter_key.as_deref(), Some("key:demo"));
        }
        settle_reservation_to(self, &handle, Decimal::ONE)
            .await
            .unwrap();
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Plan {
    Allow,
    NoLogger,
    NoLog,
    Refuse,
    Wait,
}

#[async_trait]
impl ReserveBudget for Plan {
    async fn reserve(&self) -> Result<(), BillingError> {
        match self {
            Self::Allow | Self::NoLogger | Self::NoLog => Ok(()),
            Self::Refuse => Err(BillingError::BudgetExceeded),
            Self::Wait => pending().await,
        }
    }
}

async fn logged_chat(
    State(plan): State<Plan>,
    Extension(server): Extension<Arc<ServerState>>,
    Extension(slot): Extension<ReservationSlot<ReservationHandle>>,
) -> &'static str {
    let handle = lock(&slot.0).clone().unwrap();
    assert!(!lock(&handle.0).callback_bound);
    let logged = request_state(&FailureExit::for_server(&server).unwrap(), "{}");
    if matches!(plan, Plan::NoLog) {
        lock(&logged)
            .litellm_params
            .insert("no-log".to_owned(), Json::Bool(true));
    }
    let reply = chat_reply(COMPLETION.as_bytes(), Utc::now().fixed_offset()).unwrap();
    SuccessExit::for_server(&server)
        .unwrap()
        .log_full_reply(&logged, reply);
    assert_eq!(lock(&handle.0).callback_bound, matches!(plan, Plan::Allow));
    COMPLETION
}

fn application(server: &Arc<ServerState>, ledger: &Arc<Ledger>, plan: Plan) -> Router {
    if !matches!(plan, Plan::NoLogger) {
        register(server, ledger);
    }
    let chat = Router::new()
        .route(CHAT_PATH, post(logged_chat))
        .with_state(plan);
    let mut ports = billing(server, chat);
    ports.releaser = Arc::new(BudgetRelease {
        releaser: Arc::<Ledger>::clone(ledger),
    });
    let shared = Arc::new(ports);
    let model = move || {
        let billing_ports = Arc::clone(&shared);
        async move {
            let incoming = Incoming {
                scheme: None,
                client: Some(PEER),
                x_forwarded_for: None,
                x_forwarded_proto: None,
                host: None,
                privacy: MessagePrivacy::default(),
            };
            match complete(&billing_ports, KEY_HASH, &ANALYSIS, &plan, &incoming).await {
                Ok(_) => StatusCode::OK,
                Err(error) => StatusCode::from_u16(error.status()).unwrap(),
            }
        }
    };
    Router::new()
        .route("/model", post(model))
        .layer(from_fn(bound_worker_call))
        .layer(BudgetReleaseLayer {
            releaser: Arc::clone(ledger),
            tasks: server.shared.http.tracker.clone(),
        })
}

#[rstest]
#[case::settle(Plan::Allow, StatusCode::OK, Decimal::ONE)]
#[case::unregistered(Plan::NoLogger, StatusCode::OK, Decimal::ZERO)]
#[case::suppressed(Plan::NoLog, StatusCode::OK, Decimal::ZERO)]
#[case::release(Plan::Refuse, StatusCode::PAYMENT_REQUIRED, Decimal::ZERO)]
#[case::cancel(Plan::Wait, StatusCode::REQUEST_TIMEOUT, Decimal::ZERO)]
#[tokio::test(start_paused = true)]
async fn lens_key_counter_settles_after_success_refusal_or_reservation_timeout(
    #[case] plan: Plan,
    #[case] status: StatusCode,
    #[case] spend: Decimal,
) {
    let mut server = policy_server(STAMPED, false);
    let ledger = Arc::new(Ledger(Mutex::new(Decimal::ZERO)));
    let slot = Arc::get_mut(&mut server).unwrap();
    slot.virtual_key_auth.internal_admission = Some(Arc::<Ledger>::clone(&ledger));
    let app = application(&server, &ledger, plan);
    let request = Request::post("/model").body(Body::empty()).unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), status);
    drain_tasks(&server).await;
    assert_eq!(*lock(&ledger.0), spend);
}
