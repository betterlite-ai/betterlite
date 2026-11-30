#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Extension;
use axum::http::{Request, StatusCode, header};
use axum::routing::post;
use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::auth_cache::payload::PayloadError;
use betterlite_auth::budget_admission_handoff::Settings;
use betterlite_auth::budget_admission_handoff::overlay::KeyDefaultBudgetSource;
use betterlite_auth::budget_counter::{BudgetCounter, CounterEntityType};
use betterlite_auth::key_context::view::token_view;
use betterlite_auth::reservation_admission::engine::{Admission, AdmissionRequest};
use betterlite_auth::reservation_admission::error::AdmissionError;
use betterlite_auth::reservation_cost::EstimateRequest;
use betterlite_auth::reservation_cost::error::ReservationCostError;
use betterlite_auth::reservation_counters::CounterInput;
use betterlite_auth::reservation_counters::error::ReservationCounterError;
use betterlite_auth::reservation_request::ports::{
    ReservationAdmission, ReservationCostSource, ReservationCounterSource, ReservationSettlement,
};
use betterlite_auth::reservation_settlement::counters::ScopeHold;
use betterlite_auth::reservation_settlement::entry::ReservationEntry;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMBudgetTable};
use betterlite_error::error::details::BudgetExceededDetails;
use indexmap::IndexMap;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rust_decimal::Decimal;
use serde_json::json;
use tower::ServiceExt as _;

use crate::auth::auth_common_checks::rule::CommonChecksRule;
use crate::auth::auth_tenant_budgets::TenantBudgetRule;
use crate::auth::model_grant_intersection::GrantRule;
use crate::auth::team_budget_admission::TeamBudgetRule;
use crate::routes;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;
use crate::state::budget_admission_handoff::{ReservationParts, Slot};

const CHAT_ROUTE: &str = "/v1/chat/completions";
const MASTER_KEY: &str = "secret-master-key";

fn config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: secret-master-key\n")
    .expect("the test config loads")
}

fn token(text: &str) -> UserAPIKeyAuth {
    let JsonData::Object(fields) = serde_json::from_str(text).expect("the token fixture decodes")
    else {
        panic!("the token fixture is an object");
    };
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the token fixture constructs")
}

// the rule the auth service hands the common checks stage, every field named so a case sets only its rows
fn rule(auth: Option<UserAPIKeyAuth>) -> Arc<CommonChecksRule> {
    Arc::new(CommonChecksRule {
        auth,
        team: None,
        team_cached: None,
        project: None,
        user: None,
        end_user: None,
        global_spend: None,
        skip_budget_checks: false,
        catalog: None,
        view: None,
        provider: None,
        global_model_aliases: BTreeMap::new(),
        team_lookup: None,
        teams: Arc::new(TeamBudgetRule::default()),
        tenant: Arc::new(TenantBudgetRule::default()),
        grant: Arc::new(GrantRule::default()),
        agent_access: None,
        user_alerts: None,
        end_user_budget: None,
        team_org: None,
        resources: None,
        registry: Arc::new(AgentRegistry::default()),
    })
}

// the actual B732 constructor, with the slot this task fills set before the state is shared
fn server_state(slot: Slot) -> Arc<ServerState> {
    let config = config();
    let executor = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1))
        .expect("the executor builds");
    let state_shared = Arc::new(
        shared(
            Arc::clone(&executor.bundled_catalog),
            executor.client.clone(),
            BTreeMap::new(),
        )
        .expect("the shared state builds"),
    );
    let mut server = ServerState::new(&config, Arc::new(executor), state_shared);
    server.budget_admission_handoff = slot;
    Arc::new(server)
}

async fn mark_called(Extension(reached): Extension<Arc<AtomicBool>>) -> &'static str {
    reached.store(true, Ordering::Release);
    "reached"
}

fn application(state: Arc<ServerState>, rule: Arc<CommonChecksRule>) -> Router {
    routes::router(
        state,
        Arc::new(AtomicBool::new(false)),
        Router::new().route(CHAT_ROUTE, post(mark_called)),
        Router::new(),
    )
    .layer(Extension(rule))
}

fn request_to(reached: &Arc<AtomicBool>, body: &str) -> Request<Body> {
    let mut request = Request::builder()
        .method("POST")
        .uri(CHAT_ROUTE)
        .header(header::AUTHORIZATION, format!("Bearer {MASTER_KEY}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .expect("the request builds");
    request.extensions_mut().insert(Arc::clone(reached));
    request
}

async fn run_request(
    state: Arc<ServerState>,
    rule: Arc<CommonChecksRule>,
    body: &str,
) -> (StatusCode, String, bool) {
    let reached = Arc::new(AtomicBool::new(false));
    let response = application(state, Arc::clone(&rule))
        .oneshot(request_to(&reached, body))
        .await
        .expect("the request reaches the router");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body is readable");
    let text = String::from_utf8(bytes.to_vec()).expect("the response body is UTF-8");
    (status, text, reached.load(Ordering::Acquire))
}

// the key's default-budget lookup B739 will install; the overlay reads it only when no end-user row exists
struct Defaults(Mutex<Option<LiteLLMBudgetTable>>);

impl Defaults {
    fn new(fields: serde_json::Value) -> Self {
        Self(Mutex::new(Some(
            serde_json::from_value(fields).expect("the budget fixture decodes"),
        )))
    }
}

#[async_trait]
impl KeyDefaultBudgetSource for Defaults {
    async fn key_default_budget(
        &self,
        _key_end_user_budget_id: &str,
    ) -> Result<Option<LiteLLMBudgetTable>, PayloadError> {
        Ok(self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone())
    }
}

#[tokio::test]
async fn stage_is_registered() {
    let source: Arc<dyn KeyDefaultBudgetSource> = Arc::new(Defaults::new(
        json!({"budget_id": "b1", "max_budget": 5, "tpm_limit": 7}),
    ));
    let rule = rule(Some(token(
        r#"{"token":"sk-plain","end_user_id":"eu-1","metadata":{"end_user_budget_id":"b1"}}"#,
    )));
    let slot = Slot {
        settings: Settings::default(),
        default_budget: Some(source),
        reservation: None,
    };
    let (status, body, reached) = run_request(
        server_state(slot),
        Arc::clone(&rule),
        r#"{"model":"gpt-4"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(reached, "the request reaches the downstream handler");
    let applied = rule
        .tenant
        .applied
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .expect("common checks keeps the token it applied");
    let view = token_view(&applied);
    assert_eq!(view.end_user_max_budget, Some("5".to_owned()));
    assert_eq!(view.end_user_tpm_limit, Some(7));
    assert_eq!(view.end_user_rpm_limit, None);
}

// a reservation denied by the spend backend, its counters, estimate and settlement all in place
struct DeniedReservation;

impl DeniedReservation {
    fn billable_counter() -> BudgetCounter {
        BudgetCounter {
            counter_key: "spend:key:sk-plain".to_owned(),
            max_budget: Decimal::from(100_i32),
            fallback_spend: Decimal::ZERO,
            entity_type: CounterEntityType::Key,
            entity_id: "sk-plain".to_owned(),
            source_cache_key: None,
            spend_log_entity_id: None,
            window_duration: None,
            window_start: None,
        }
    }
}

#[async_trait]
impl ReservationCounterSource for DeniedReservation {
    async fn counters(
        &self,
        _input: &CounterInput<'_>,
    ) -> Result<Vec<BudgetCounter>, ReservationCounterError> {
        Ok(vec![Self::billable_counter()])
    }
}

#[async_trait]
impl ReservationCostSource for DeniedReservation {
    async fn input_tokens(
        &self,
        _request: &EstimateRequest<'_>,
    ) -> Result<IndexMap<String, usize>, ReservationCostError> {
        Ok(IndexMap::from([("input".to_owned(), 3_usize)]))
    }

    async fn max_cost(
        &self,
        _request: &EstimateRequest<'_>,
        _input_token_counts: Option<&IndexMap<String, usize>>,
    ) -> Result<Option<Decimal>, ReservationCostError> {
        Ok(Some(Decimal::from(10_i32)))
    }

    async fn input_cost(
        &self,
        _request: &EstimateRequest<'_>,
        _input_token_counts: Option<&IndexMap<String, usize>>,
    ) -> Result<Option<Decimal>, ReservationCostError> {
        Ok(Some(Decimal::from(2_i32)))
    }
}

#[async_trait]
impl ReservationAdmission for DeniedReservation {
    async fn admit(
        &self,
        _request: &AdmissionRequest<'_>,
        _applied_entries: &mut Vec<ReservationEntry>,
    ) -> Result<Admission, AdmissionError> {
        Err(AdmissionError::BudgetExceeded {
            details: Box::new(BudgetExceededDetails {
                current_cost: Decimal::from(5_i32),
                max_budget: Decimal::from(4_i32),
                message: Some("over budget".to_owned()),
                provider: String::new(),
                entity_type: Some("key".to_owned()),
                entity_id: Some("sk-plain".to_owned()),
                status_code: 429,
            }),
        })
    }
}

struct Held;

impl ScopeHold for Held {}

#[async_trait]
impl ReservationSettlement for DeniedReservation {
    fn enter_scope(&self, _counter_keys: &BTreeSet<String>) -> Box<dyn ScopeHold + Send + '_> {
        Box::new(Held)
    }

    async fn release_entries(
        &self,
        _entries: &mut [ReservationEntry],
        _default_reserved_cost: Decimal,
    ) {
    }
}

fn denied_parts() -> ReservationParts {
    ReservationParts {
        counters: Arc::new(DeniedReservation),
        costs: Arc::new(DeniedReservation),
        admission: Arc::new(DeniedReservation),
        settlement: Arc::new(DeniedReservation),
        leases: None,
        tasks: None,
        redis_default_ttl: 0,
        request_timeout: Duration::ZERO,
        budget_exceeded_status: 429,
        throttle_percentage: None,
    }
}

#[tokio::test]
async fn failure_stops_downstream() {
    let slot = Slot {
        settings: Settings::default(),
        default_budget: None,
        reservation: Some(Arc::new(denied_parts())),
    };
    let rule = rule(Some(token(r#"{"token":"sk-plain"}"#)));
    let (status, body, reached) =
        run_request(server_state(slot), rule, r#"{"model":"gpt-4"}"#).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert!(body.contains("\"type\":\"budget_exceeded\""), "{body}");
    assert!(body.contains("\"param\":null"), "{body}");
    assert!(body.contains("\"code\":\"429\""), "{body}");
    assert!(
        !reached,
        "the reservation failure stops the downstream handler"
    );
}
