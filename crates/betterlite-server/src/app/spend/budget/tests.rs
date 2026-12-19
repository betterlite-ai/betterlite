#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::http::Request;
use betterlite_auth::auth_key_validation::constructed_identity;
use betterlite_auth::current_spend::{SpendQuery, WindowDescriptors};
use betterlite_auth::resolved_key::auth::{AuthInput, ParentOtelSpan, UserAPIKeyAuth};
use betterlite_auth::session_auth::with_parent_span_of;
use betterlite_auth::spend_increments::error::SpendIncrementError;
use betterlite_auth::spend_writes::error::{LayersError, SpendWriteError};
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_core::api::request_body::{ParsedBody, RequestBodyInput};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::BudgetExceededDetails;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::SecretString;
use tokio_util::task::TaskTracker;

use super::shadow_spend;
use crate::auth::auth_admission::install::{AdmissionFacts, install_rule};
use crate::auth::auth_identity::{
    AuthBackend, StageFailure, StageInput, prefetch_stage, stage_input,
};
use crate::auth::auth_key_validation::adapters::Ports;
use crate::auth::auth_key_validation::dependencies;
use crate::auth_context::testing::{MASTER_TEXT, master_caller};
use crate::budget_services::production::{ProductionBudget, build};
use crate::budget_services::tests::support::{disabled_services, seed_spend};
use crate::routes::tests::{empty_config, state_for};
use crate::server::shared_state::shared;
use crate::state::ServerState;
use crate::state::auth_key_validation::Slot as ValidationSlot;
use crate::state::auth_model_budgets::Slot as ModelBudgetSlot;
use crate::state::shared::Shared;
use crate::state::virtual_key_auth::Slot as VirtualKeySlot;

const KEY_HASH: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
const USER: &str = "budget-user";
const TEAM: &str = "budget-team";
const END_USER: &str = "budget-end-user";
const MODEL: &str = "gpt-4o";
const CAP: &str = r#"{"gpt-4o": {"max_budget": 2, "budget_duration": "1d"}}"#;
const SHADOW_KEY: &str = "spend:shadow_eval:job-1";
const CHARGED: &str = r#"{"id": "charge", "trace_id": "trace", "session_id": "session", "call_type": "completion",
    "response_cost": 3, "status": "success",
    "status_fields": {"llm_api_status": "success", "guardrail_status": "not_run"},
    "total_tokens": 0, "prompt_tokens": 0, "completion_tokens": 0,
    "startTime": 0, "endTime": 0, "completionStartTime": 0, "response_time": 0,
    "model_map_information": {}, "model": "gpt-4o", "model_group": "gpt-4o", "api_base": "",
    "metadata": {"user_api_key_hash": "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210",
        "user_api_key_team_id": "budget-team", "user_api_key_user_id": "budget-user",
        "user_api_key_end_user_id": "budget-end-user"},
    "end_user": "budget-end-user",
    "saved_cache_cost": 0, "request_tags": [], "model_parameters": {}, "hidden_params": {}}"#;

fn runtime_shared() -> Shared {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    shared(BundledCatalog::default().get(), client, BTreeMap::new()).unwrap()
}

fn capped_token() -> UserAPIKeyAuth {
    let fields = BTreeMap::from([
        ("token".to_owned(), JsonData::String(KEY_HASH.to_owned())),
        ("user_id".to_owned(), JsonData::String(USER.to_owned())),
        ("team_id".to_owned(), JsonData::String(TEAM.to_owned())),
        (
            "model_max_budget".to_owned(),
            serde_json::from_str(CAP).unwrap(),
        ),
        (
            "budget_fallbacks".to_owned(),
            serde_json::from_str(r#"{"primary":["gpt-4o"]}"#).unwrap(),
        ),
    ]);
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

// the success event the limiter's callback charges: the named caps decide which entities pay the cost
fn charge(cap_fields: &[&str], cost: i32) -> Arc<LoggerEvent> {
    let mut payload: StandardLoggingPayload = serde_json::from_str(CHARGED).unwrap();
    payload.response_cost = Decimal::from(cost);
    let cap: Json = serde_json::from_str(CAP).unwrap();
    let metadata = cap_fields
        .iter()
        .map(|&field| (field.to_owned(), cap.clone()))
        .collect::<IndexMap<String, Json>>();
    Arc::new(LoggerEvent {
        payload: Arc::new(payload),
        dynamic_params: Arc::new(Json::Object(IndexMap::new())),
        litellm_metadata: Arc::new(metadata),
        stream: false,
        guardrail_snapshot: None,
    })
}

fn refusal(error: ErrorClass) -> Box<BudgetExceededDetails> {
    let ErrorClass::BudgetExceeded(details) = error else {
        panic!("expected a model budget refusal, got {error:?}");
    };
    details
}

// a store without a pool: the settlement engine runs, and nothing in these tests reaches the database
fn settled_shared() -> Shared {
    let mut resources = runtime_shared();
    let budget = build(ProductionBudget {
        db: Some(Arc::new(PostgresStore { pool: None })),
        auth_cache: Arc::clone(&resources.auth_cache),
        catalog: Arc::clone(&resources.bundled_catalog),
        tasks: TaskTracker::new(),
        reservations_enabled: false,
        spend_counter_cache: Arc::clone(&resources.spend_counter_cache),
    })
    .unwrap();
    resources.budget = budget.services;
    resources
}

#[tokio::test]
async fn budget_auth_slots_see_the_callback_charge() {
    let resources = runtime_shared();
    let config = empty_config();
    let slot = ModelBudgetSlot::new(&config, &resources);
    let validation = ValidationSlot::new(&config, &resources);
    let token = capped_token();
    let key_port = slot.key_limiter.as_deref().unwrap();
    assert!(
        key_port
            .is_key_within_model_budget(&token, MODEL)
            .await
            .unwrap()
    );

    let callback = resources.budget.callback();
    let key_and_user = [
        "user_api_key_model_max_budget",
        "user_api_key_user_model_max_budget",
        "user_api_key_end_user_model_max_budget",
    ];
    callback
        .async_log_success_event(charge(&key_and_user, 3_i32))
        .await
        .unwrap();
    let team_only = ["user_api_key_team_model_max_budget"];
    callback
        .async_log_success_event(charge(&team_only, 4_i32))
        .await
        .unwrap();

    let key = refusal(
        key_port
            .is_key_within_model_budget(&token, MODEL)
            .await
            .unwrap_err(),
    );
    assert_eq!(key.entity_id.as_deref(), Some(KEY_HASH));
    assert_eq!(key.current_cost, Decimal::from(3_i32));
    assert_eq!(key.max_budget, Decimal::from(2_i32));
    assert_account_charges(&slot, &validation).await;
}

async fn assert_account_charges(slot: &ModelBudgetSlot, validation: &ValidationSlot) {
    let caps = serde_json::from_str(CAP).unwrap();
    let user_port = slot.user_limiter.as_deref().unwrap();
    let team_port = slot.team_limiter.as_deref().unwrap();
    let user = refusal(
        user_port
            .is_user_within_model_budget(USER, &caps, MODEL)
            .await
            .unwrap_err(),
    );
    assert_eq!(user.entity_id.as_deref(), Some(USER));
    assert_eq!(user.current_cost, Decimal::from(3_i32));
    let team = refusal(
        team_port
            .is_team_within_model_budget(TEAM, &caps, None, MODEL)
            .await
            .unwrap_err(),
    );
    assert_eq!(team.entity_id.as_deref(), Some(TEAM));
    assert_eq!(team.current_cost, Decimal::from(4_i32));
    // the end-user port is read where auth composes its dependencies, so the charge must reach it there
    let ports = Ports::new();
    let deps = dependencies(validation, &ports, None);
    let end_user = refusal(
        deps.end_user_model_budget
            .unwrap()
            .is_end_user_within_model_budget(END_USER, &caps, MODEL)
            .await
            .unwrap_err(),
    );
    assert_eq!(end_user.entity_id.as_deref(), Some(END_USER));
    assert_eq!(end_user.current_cost, Decimal::from(3_i32));
}

#[test]
fn budget_central_cells_hold_the_shared_instances() {
    let resources = runtime_shared();
    let slot = VirtualKeySlot::new(&empty_config(), &resources);
    let router = slot.central_ports.router.lock().unwrap().clone().unwrap();
    assert!(Arc::ptr_eq(&router, &resources.router_views));
    let budget = slot.central_ports.budget.lock().unwrap().clone().unwrap();
    assert!(Arc::ptr_eq(&budget, &resources.budget));
}

#[tokio::test]
async fn budget_central_spend_read_answers_instead_of_refusing() {
    let state = state_for(&empty_config());
    seed_spend(
        &state.shared.spend_counter_cache,
        "spend:key:budget-key",
        2.5_f64,
    );
    let tasks = TaskTracker::new();
    let ports = state
        .virtual_key_auth
        .central_ports
        .install(&state, || None, &tasks)
        .unwrap();
    let query = SpendQuery {
        counter_key: "spend:key:budget-key",
        fallback_spend: Decimal::ZERO,
        max_budget: Some(Decimal::from(10_i32)),
        window: WindowDescriptors {
            entity_type: None,
            entity_id: None,
            duration: None,
            start: None,
        },
        fallback_authoritative: false,
    };
    let spend = ports.collaborators.spend.read_spend(&query).await.unwrap();
    assert_eq!(spend, Decimal::new(25_i64, 1_u32));
}

#[tokio::test]
async fn budget_auth_slot_fallback_port_is_the_shared_limiter() {
    let resources = runtime_shared();
    let slot = ModelBudgetSlot::new(&empty_config(), &resources);
    let token = capped_token();
    let limiter = slot.key_limiter.as_ref().unwrap();
    assert!(Arc::ptr_eq(limiter, &resources.budget.key_limiter()));
    let fallback = limiter
        .fallback_model_within_budget(&token, "primary")
        .await
        .unwrap();
    assert_eq!(fallback.as_deref(), Some(MODEL));
    resources
        .budget
        .callback()
        .async_log_success_event(charge(&["user_api_key_model_max_budget"], 2_i32))
        .await
        .unwrap();
    let exhausted = limiter
        .fallback_model_within_budget(&token, "primary")
        .await
        .unwrap();
    assert_eq!(exhausted, None);
}

fn completion_request(data: &[u8]) -> Request<Body> {
    let mut request = Request::post("/v1/chat/completions")
        .body(Body::empty())
        .unwrap();
    let input = RequestBodyInput {
        cached_body: Some(ParsedBody::from_client_body(
            serde_json::from_slice(data).unwrap(),
        )),
        method: "POST".to_owned(),
        route_path: "/v1/chat/completions".to_owned(),
        body: data.to_vec(),
        headers: BTreeMap::new(),
        query_params: BTreeMap::new(),
        client_requested_model: None,
        form_fields: None,
    };
    request.extensions_mut().insert(input);
    request
}

async fn installed_budget_stage(
    state: &Arc<ServerState>,
    data: &'static [u8],
    span: Option<ParentOtelSpan>,
) -> StageInput {
    let master = SecretString::from(MASTER_TEXT);
    let context = master_caller();
    let bytes = Bytes::from_static(data);
    let mut request = completion_request(data);
    request.extensions_mut().insert(Arc::clone(state));
    let session = constructed_identity(None, None, span).unwrap();
    let token = with_parent_span_of(&capped_token(), &session);
    install_rule(
        &mut request,
        AdmissionFacts {
            token: &token,
            context: &context,
            bytes: &bytes,
            master: Some(&master),
            force_virtual_key_checks: false,
            stage_loop: true,
            api_key: SecretString::from("sk-capped"),
            cli_model: None,
        },
    )
    .await
    .unwrap();
    stage_input(
        AuthBackend::AuthModelBudgets,
        &request,
        Some(&context),
        &state.auth_request_models.resolver,
        Some(&bytes),
    )
    .unwrap()
}

#[rstest]
#[case::single(br#"{"model":"gpt-4o"}"#, None)]
#[case::second(br#"{"model":["other","gpt-4o"]}"#, None)]
#[case::traced(br#"{"model":"gpt-4o"}"#, Some(ParentOtelSpan::Opaque))]
#[tokio::test]
async fn budget_stage_enforces_the_key_resolved_for_model_access(
    #[case] data: &'static [u8],
    #[case] span: Option<ParentOtelSpan>,
) {
    let state = state_for(&empty_config());
    let stage = Box::pin(installed_budget_stage(&state, data, span)).await;
    prefetch_stage(stage.clone()).await.unwrap();
    state
        .shared
        .budget
        .callback()
        .async_log_success_event(charge(&["user_api_key_model_max_budget"], 2_i32))
        .await
        .unwrap();
    let Err(StageFailure::ModelBudgets(exception)) = prefetch_stage(stage).await else {
        panic!("the resolved key has reached its cap");
    };
    assert_eq!(exception.code, "422");
    assert_eq!(exception.error_type, "budget_exceeded");
    assert!(exception.param.is_none());
}

#[tokio::test]
async fn budget_shadow_pair_writes_through_the_shared_counter_cache() {
    let resources = settled_shared();
    let pair = shadow_spend(&resources);
    (pair.write_spend)(SHADOW_KEY.to_owned(), Decimal::from(2_i32))
        .await
        .unwrap();
    (pair.write_spend)(SHADOW_KEY.to_owned(), Decimal::from(3_i32))
        .await
        .unwrap();

    let read = (pair.read_spend)(SHADOW_KEY.to_owned(), Decimal::ZERO, Decimal::from(100_i32))
        .await
        .unwrap();
    assert_eq!(read, Decimal::from(5_i32));
    // a second reader over the same cache, with no engine of its own, proves the write landed in shared.spend_counter_cache
    let counters = disabled_services(&resources.spend_counter_cache)
        .spend_counters()
        .unwrap();
    let stored = counters
        .reader
        .read_spend(SHADOW_KEY, Decimal::ZERO, Decimal::MAX)
        .await
        .unwrap();
    assert_eq!(stored, Decimal::from(5_i32));
}

#[tokio::test]
async fn budget_shadow_pair_reads_the_shared_counter_cache() {
    let resources = runtime_shared();
    seed_spend(&resources.spend_counter_cache, SHADOW_KEY, 1.5_f64);
    let pair = shadow_spend(&resources);

    let seeded = (pair.read_spend)(SHADOW_KEY.to_owned(), Decimal::from(9_i32), Decimal::MAX)
        .await
        .unwrap();
    assert_eq!(seeded, Decimal::new(15_i64, 1_u32));
    let missing = (pair.read_spend)(
        "spend:shadow_eval:other".to_owned(),
        Decimal::from(7_i32),
        Decimal::MAX,
    )
    .await
    .unwrap();
    assert_eq!(missing, Decimal::from(7_i32));
}

#[tokio::test]
async fn budget_shadow_write_returns_the_counter_error_unchanged() {
    let resources = runtime_shared();
    let pair = shadow_spend(&resources);
    let error = (pair.write_spend)(SHADOW_KEY.to_owned(), Decimal::ONE)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        SpendIncrementError::Write(SpendWriteError::Layers(LayersError::Unavailable))
    ));
    let read = (pair.read_spend)(SHADOW_KEY.to_owned(), Decimal::ONE, Decimal::MAX)
        .await
        .unwrap();
    assert_eq!(read, Decimal::ONE);
}
