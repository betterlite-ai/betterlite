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
use betterlite_auth::auth_key_budgets::money::Money;
use betterlite_auth::auth_pricing::cache::ZeroCostCache;
use betterlite_auth::auth_pricing::catalog::{
    ModelGroupCosts, PricingCatalog, PricingDeployment, PricingError,
};
use betterlite_auth::budget_admission_handoff::Settings;
use betterlite_auth::budget_admission_handoff::overlay::KeyDefaultBudgetSource;
use betterlite_auth::budget_counter::{BudgetCounter, CounterEntityType};
use betterlite_auth::key_context::view::token_view;
use betterlite_auth::reservation_admission::engine::{Admission, AdmissionRequest};
use betterlite_auth::reservation_admission::error::AdmissionError;
use betterlite_auth::reservation_counters::CounterInput;
use betterlite_auth::reservation_counters::error::ReservationCounterError;
use betterlite_auth::reservation_request::ports::{
    ReservationAdmission, ReservationCounterSource, ReservationLeases, ReservationSettlement,
};
use betterlite_auth::reservation_settlement::counters::ScopeHold;
use betterlite_auth::reservation_settlement::entry::{
    ReservationEntry, counter_to_reservation_entry,
};
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_core::api::request_body::ParsedBody;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMBudgetTable};
use betterlite_error::error::details::BudgetExceededDetails;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::middleware::budget_release::{BudgetReleaseLayer, ReservationReleaser};
use betterlite_tokenizer::reservation::schedule::BoundedPool;
use rstest::rstest;
use rust_decimal::Decimal;
use serde_json::Number;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use crate::auth::auth_common_checks::rule::CommonChecksRule;
use crate::auth::auth_tenant_budgets::TenantBudgetRule;
use crate::auth::model_grant_intersection::GrantRule;
use crate::auth::team_budget_admission::TeamBudgetRule;
use crate::budget_services::reservation_ports::{RequestCounters, ReservationBackend};
use crate::proxy_router::handle::RouterHandle;
use crate::router_views::RouterViews;
use crate::routes;
use crate::routes::tests::state_for;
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

pub(crate) fn token(text: &str) -> UserAPIKeyAuth {
    let JsonData::Object(fields) = serde_json::from_str(text).expect("the token fixture decodes")
    else {
        panic!("the token fixture is an object");
    };
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the token fixture constructs")
}

// the rule the auth service hands the common checks stage, every field named so a case sets only its rows
fn rule(auth: Option<UserAPIKeyAuth>) -> Arc<CommonChecksRule> {
    rule_with_catalog(auth, None)
}

fn rule_with_catalog(
    auth: Option<UserAPIKeyAuth>,
    catalog: Option<Arc<dyn PricingCatalog>>,
) -> Arc<CommonChecksRule> {
    Arc::new(CommonChecksRule {
        auth,
        team: None,
        team_cached: None,
        project: None,
        user: None,
        end_user: None,
        global_spend: None,
        skip_budget_checks: false,
        catalog,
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
        reservation_counters: Some(Arc::new(BillableCounters)),
    })
}

// the shared test constructor, with the slot this task fills set before the state is handed out
fn server_state(slot: Slot) -> Arc<ServerState> {
    let mut state = state_for(&config());
    Arc::get_mut(&mut state)
        .expect("the state is uniquely held")
        .budget_admission_handoff = slot;
    state
}

async fn mark_called(Extension(reached): Extension<Arc<AtomicBool>>) -> &'static str {
    reached.store(true, Ordering::Release);
    "reached"
}

fn application(state: Arc<ServerState>, rule: Arc<CommonChecksRule>) -> Router {
    routes::tests::router(
        state,
        Router::new().route(CHAT_ROUTE, post(mark_called)),
        Router::new(),
    )
    .layer(Extension(rule))
}

fn request_to(reached: &Arc<AtomicBool>, body: &str, content_type: &str) -> Request<Body> {
    let mut request = Request::builder()
        .method("POST")
        .uri(CHAT_ROUTE)
        .header(header::AUTHORIZATION, format!("Bearer {MASTER_KEY}"))
        .header(header::CONTENT_TYPE, content_type)
        .body(Body::from(body.to_owned()))
        .expect("the request builds");
    request.extensions_mut().insert(Arc::clone(reached));
    request
}

// the request as the auth chain buffered it, with the rewrite's parsed body when a case supplies one
async fn run_request(
    server: Arc<ServerState>,
    rule: Arc<CommonChecksRule>,
    body: &str,
    content_type: &str,
    parsed_body: Option<&str>,
) -> (StatusCode, String, bool) {
    let reached = Arc::new(AtomicBool::new(false));
    let mut request = request_to(&reached, body, content_type);
    if let Some(parsed) = parsed_body {
        request
            .extensions_mut()
            .insert(ParsedBody::from_client_body(
                serde_json::from_str(parsed).expect("the parsed body fixture decodes"),
            ));
    }
    let response = application(server, rule)
        .oneshot(request)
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
    fn new(fields: &str) -> Self {
        Self(Mutex::new(Some(
            serde_json::from_str(fields).expect("the budget fixture decodes"),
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
        r#"{"budget_id": "b1", "max_budget": 5, "tpm_limit": 7}"#,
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
        "application/json",
        None,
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

// the verdict the scripted admission answers: the three failure arms and the admit path
#[derive(Clone, Copy)]
enum Verdict {
    Admit,
    Deny,
    Unavailable,
    Overflow,
}

// the counter list the central ports would hand the rule: one key counter with room for any estimate
struct BillableCounters;

#[async_trait]
impl ReservationCounterSource for BillableCounters {
    async fn counters(
        &self,
        _input: &CounterInput<'_>,
    ) -> Result<Vec<BudgetCounter>, ReservationCounterError> {
        Ok(vec![BudgetCounter {
            counter_key: "spend:key:sk-plain".to_owned(),
            max_budget: Decimal::from(100_i32),
            fallback_spend: Decimal::ZERO,
            entity_type: CounterEntityType::Key,
            entity_id: "sk-plain".to_owned(),
            source_cache_key: None,
            spend_log_entity_id: None,
            window_duration: None,
            window_start: None,
        }])
    }
}

// one request's counters whose admission answers the configured verdict; the estimate is the production one
struct ScriptedReservation {
    verdict: Verdict,
}

#[async_trait]
impl ReservationAdmission for ScriptedReservation {
    async fn admit(
        &self,
        request: &AdmissionRequest<'_>,
        applied_entries: &mut Vec<ReservationEntry>,
    ) -> Result<Admission, AdmissionError> {
        match self.verdict {
            Verdict::Admit => {}
            Verdict::Deny => {
                return Err(AdmissionError::BudgetExceeded {
                    details: Box::new(BudgetExceededDetails {
                        current_cost: Decimal::from(5_i32),
                        max_budget: Decimal::from(4_i32),
                        message: Some("over budget".to_owned()),
                        provider: String::new(),
                        entity_type: Some("key".to_owned()),
                        entity_id: Some("sk-plain".to_owned()),
                        status_code: 429,
                    }),
                });
            }
            Verdict::Unavailable => {
                return Err(AdmissionError::Unavailable {
                    counter_key: "spend:key:sk-plain".to_owned(),
                });
            }
            Verdict::Overflow => return Err(AdmissionError::Overflow),
        }
        applied_entries.push(counter_to_reservation_entry(
            &request.counters[0],
            request.reservation_cost,
        ));
        Ok(Admission {
            reserved_cost: request.reservation_cost,
        })
    }
}

struct Held;

impl ScopeHold for Held {}

#[async_trait]
impl ReservationSettlement for ScriptedReservation {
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

impl RequestCounters for ScriptedReservation {
    fn redis_default_ttl(&self) -> Option<i64> {
        None
    }
}

// A skipped request has no scripted admission and must never open the counter backend.
struct ScriptedBackend {
    verdict: Option<Verdict>,
}

impl ReservationBackend for ScriptedBackend {
    fn open(&self) -> Box<dyn RequestCounters> {
        Box::new(ScriptedReservation {
            verdict: self.verdict.expect("only billable requests open counters"),
        })
    }
}

#[async_trait]
impl ReservationLeases for ScriptedBackend {
    async fn refresh(&self, _counter_key: &str) {}
}

// no router is installed, so the estimate prices the bundled model from the cost service's public lookup
fn reservation_parts(verdict: Option<Verdict>) -> ReservationParts {
    ReservationParts {
        backend: Arc::new(ScriptedBackend { verdict }),
        router_views: Arc::new(RouterViews {
            handle: Arc::new(RouterHandle::new(None)),
        }),
        pool: BoundedPool::new(1),
        tasks: TaskTracker::new(),
        request_timeout: Duration::ZERO,
        budget_exceeded_status: 429,
        throttle_percentage: None,
    }
}

#[rstest]
#[case::budget_exceeded(
    Verdict::Deny,
    StatusCode::TOO_MANY_REQUESTS,
    "budget_exceeded",
    "\"param\":null",
    "over budget"
)]
#[case::unavailable(
    Verdict::Unavailable,
    StatusCode::SERVICE_UNAVAILABLE,
    "auth_error",
    "\"param\":\"None\"",
    "Budget enforcement unavailable"
)]
#[case::overflow(
    Verdict::Overflow,
    StatusCode::UNAUTHORIZED,
    "auth_error",
    "\"param\":\"None\"",
    "Authentication Error, the reservation cost is outside the decimal range"
)]
#[tokio::test]
async fn failure_stops_downstream(
    #[case] verdict: Verdict,
    #[case] expected: StatusCode,
    #[case] expected_type: &str,
    #[case] expected_param: &str,
    #[case] detail: &str,
) {
    let slot = Slot {
        settings: Settings::default(),
        default_budget: None,
        reservation: Some(Arc::new(reservation_parts(Some(verdict)))),
    };
    let rule = rule(Some(token(r#"{"token":"sk-plain"}"#)));
    let (status, body, reached) = run_request(
        server_state(slot),
        rule,
        r#"{"model":"gpt-4"}"#,
        "application/json",
        None,
    )
    .await;
    assert_eq!(status, expected, "{body}");
    assert!(
        body.contains(&format!("\"type\":\"{expected_type}\"")),
        "{body}"
    );
    assert!(body.contains(expected_param), "{body}");
    assert!(
        body.contains(&format!("\"code\":\"{}\"", expected.as_u16())),
        "{body}"
    );
    assert!(body.contains(detail), "{body}");
    assert!(
        !reached,
        "the reservation failure stops the downstream handler"
    );
}

// the pricing B855's router answers with: gpt-4 is a free model group, everything else unpriced
#[derive(Debug)]
struct FreeCatalog {
    deployments: BTreeMap<String, Vec<PricingDeployment>>,
    costs: BTreeMap<String, JsonObject>,
}

impl PricingCatalog for FreeCatalog {
    fn model_group_info(&self, model: &str) -> Result<Option<ModelGroupCosts>, PricingError> {
        if model != "gpt-4" {
            return Ok(None);
        }
        Ok(Some(ModelGroupCosts {
            input_cost_per_token: Some(Money::Finite(Decimal::ZERO)),
            output_cost_per_token: Some(Money::Finite(Decimal::ZERO)),
        }))
    }

    fn model_list(&self, model: &str) -> Result<Vec<PricingDeployment>, PricingError> {
        Ok(self.deployments.get(model).cloned().unwrap_or_default())
    }

    fn deployment_model_info(
        &self,
        _model_id: &str,
        _model_name: &str,
    ) -> Result<Option<JsonObject>, PricingError> {
        Ok(None)
    }

    fn raw_cost_entry(&self, model_id: &str) -> Option<&JsonObject> {
        self.costs.get(model_id)
    }

    fn zero_cost_cache(&self) -> Option<&ZeroCostCache> {
        None
    }
}

fn object(entries: &[(&str, Json)]) -> JsonObject {
    entries
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect()
}

fn free_catalog() -> FreeCatalog {
    FreeCatalog {
        deployments: BTreeMap::from([(
            "gpt-4".to_owned(),
            vec![PricingDeployment {
                litellm_params: JsonObject::new(),
                model_info: object(&[("id", Json::Text("gpt-4-free".to_owned()))]),
            }],
        )]),
        costs: BTreeMap::from([(
            "gpt-4-free".to_owned(),
            object(&[
                ("input_cost_per_token", Json::Number(Number::from(0_i32))),
                ("output_cost_per_token", Json::Number(Number::from(0_i32))),
            ]),
        )]),
    }
}

#[tokio::test]
async fn missing_counter_source_skips_the_reservation() {
    let slot = Slot {
        settings: Settings::default(),
        default_budget: None,
        reservation: Some(Arc::new(reservation_parts(None))),
    };
    let mut checks = rule(Some(token(r#"{"token":"sk-plain","max_budget":1}"#)));
    Arc::get_mut(&mut checks).unwrap().reservation_counters = None;
    let (status, body, reached) = run_request(
        server_state(slot),
        checks,
        r#"{"model":"gpt-4"}"#,
        "application/json",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(reached);
}

#[tokio::test]
async fn free_model_skips_the_reservation() {
    let slot = Slot {
        settings: Settings::default(),
        default_budget: None,
        reservation: Some(Arc::new(reservation_parts(None))),
    };
    let catalog: Arc<dyn PricingCatalog> = Arc::new(free_catalog());
    let rule = rule_with_catalog(Some(token(r#"{"token":"sk-plain"}"#)), Some(catalog));
    let (status, body, reached) = run_request(
        server_state(slot),
        rule,
        r#"{"model":"gpt-4"}"#,
        "application/json",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(reached, "the free model reaches the downstream handler");
}

// the auth chain's reader decodes a form body, so the free model inside it skips the reservation too
#[tokio::test]
async fn form_body_decides_the_skip() {
    let slot = Slot {
        settings: Settings::default(),
        default_budget: None,
        reservation: Some(Arc::new(reservation_parts(None))),
    };
    let catalog: Arc<dyn PricingCatalog> = Arc::new(free_catalog());
    let rule = rule_with_catalog(Some(token(r#"{"token":"sk-plain"}"#)), Some(catalog));
    let (status, body, reached_after) = run_request(
        server_state(slot),
        rule,
        "model=gpt-4&messages=hi",
        "application/x-www-form-urlencoded",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        reached_after,
        "the free model in the form body skips the reservation"
    );
}

// the rewrite's parsed body is the dict the owned functions take, not the original bytes
#[tokio::test]
async fn parsed_body_extension_decides_the_skip() {
    let slot = Slot {
        settings: Settings::default(),
        default_budget: None,
        reservation: Some(Arc::new(reservation_parts(None))),
    };
    let catalog: Arc<dyn PricingCatalog> = Arc::new(free_catalog());
    let rule = rule_with_catalog(Some(token(r#"{"token":"sk-plain"}"#)), Some(catalog));
    let (status, body, reached_after) = run_request(
        server_state(slot),
        rule,
        r#"{"model":"gpt-5"}"#,
        "application/json",
        Some(r#"{"model":"gpt-4"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        reached_after,
        "the rewrite's parsed body decides the skip, not the original bytes"
    );
}

// the reverse direction: the parsed body's priced model outranks the free bytes, so the denied reservation reaches the client
#[tokio::test]
async fn parsed_body_extension_decides_the_reservation() {
    let slot = Slot {
        settings: Settings::default(),
        default_budget: None,
        reservation: Some(Arc::new(reservation_parts(Some(Verdict::Deny)))),
    };
    let catalog: Arc<dyn PricingCatalog> = Arc::new(free_catalog());
    let rule = rule_with_catalog(Some(token(r#"{"token":"sk-plain"}"#)), Some(catalog));
    let (status, body, reached_after) = run_request(
        server_state(slot),
        rule,
        r#"{"model":"gpt-4"}"#,
        "application/json",
        Some(r#"{"model":"gpt-5"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert!(
        !reached_after,
        "the parsed body's priced model is enforced, not the free bytes"
    );
}

// the release layer's recording half of ReservationReleaser, so the handoff's slot write is observable
struct Releasing {
    released: Mutex<Vec<Decimal>>,
}

#[derive(Debug, thiserror::Error)]
#[error("the release never fails")]
struct ReleaseFailed;

#[async_trait]
impl ReservationReleaser for Releasing {
    type Reservation = ReservationHandle;
    type Error = ReleaseFailed;

    async fn release(&self, reservation: &ReservationHandle) -> Result<(), ReleaseFailed> {
        let reserved_cost = reservation
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .reserved_cost;
        self.released
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(reserved_cost);
        Ok(())
    }
}

#[tokio::test]
async fn reservation_reaches_the_release_slot() {
    let slot = Slot {
        settings: Settings::default(),
        default_budget: None,
        reservation: Some(Arc::new(reservation_parts(Some(Verdict::Admit)))),
    };
    let rule = rule(Some(token(r#"{"token":"sk-plain"}"#)));
    let releaser = Arc::new(Releasing {
        released: Mutex::new(Vec::new()),
    });
    let release = BudgetReleaseLayer {
        releaser: Arc::clone(&releaser),
        tasks: TaskTracker::new(),
    };
    let reached = Arc::new(AtomicBool::new(false));
    let response = application(server_state(slot), rule)
        .layer(release)
        .oneshot(request_to(
            &reached,
            r#"{"model":"gpt-4"}"#,
            "application/json",
        ))
        .await
        .expect("the request reaches the router");
    assert_eq!(response.status(), StatusCode::OK);
    assert!(reached.load(Ordering::Acquire));
    let released_costs = releaser
        .released
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(
        released_costs,
        vec![Decimal::new(49_152_i64, 5)],
        "the bundled gpt-4 estimate, 8192 input tokens at 0.00003 and 4096 output tokens at 0.00006, reaches the release layer"
    );
}
