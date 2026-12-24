#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::http::Request;
use betterlite_auth::auth_key_validation::constructed_identity;
use betterlite_auth::budget_counter::CounterEntityType;
use betterlite_auth::current_spend::{SpendQuery, WindowDescriptors};
use betterlite_auth::reservation_settlement::entry::ReservationEntry;
use betterlite_auth::reservation_settlement::error::SettlementError;
use betterlite_auth::reservation_settlement::handle::ReservationState;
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
use betterlite_logging::logging_interactions::reservation::ReservationRelease as _;
use betterlite_models::call_helpers::metadata::MetadataMap;
use betterlite_models::decisions::Json;
use betterlite_models::source::CatalogStore;
use indexmap::IndexMap;
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::SecretString;
use tokio_util::task::TaskTracker;

use super::{
    InteractionReleaseError, ReservationPayloadError, entity_type, interaction_release,
    reservation_handle, shadow_spend,
};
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
const COUNTER: &str = "spend:user:u1";
const RESERVATION: &str = r#"{"reserved_cost": 5, "input_cost": 1.5, "finalized": false, "callback_bound": false,
    "entries": [{"counter_key": "spend:user:u1", "entity_type": "User", "entity_id": "u1",
        "reserved_cost": 5, "applied_adjustment": 0}]}"#;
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
    shared(Arc::new(CatalogStore::bundled()), client, BTreeMap::new()).unwrap()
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
        catalog: Arc::clone(&resources.model_cost.load().catalog),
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

fn reservation() -> MetadataMap {
    serde_json::from_str(RESERVATION).unwrap()
}

// malformed reservation cases change one field of this valid record so validation reaches the field under test
fn patched(key: &str, value: Option<&str>) -> MetadataMap {
    let mut map = reservation();
    match value {
        Some(text) => {
            map.insert(key.to_owned(), serde_json::from_str(text).unwrap());
        }
        None => {
            map.shift_remove(key);
        }
    }
    map
}

async fn stored_spend(resources: &Shared) -> Decimal {
    disabled_services(&resources.spend_counter_cache)
        .spend_counters()
        .unwrap()
        .reader
        .read_spend(COUNTER, Decimal::ZERO, Decimal::MAX)
        .await
        .unwrap()
}

#[tokio::test]
async fn budget_interaction_release_settles_the_reserved_counter() {
    let resources = settled_shared();
    seed_spend(&resources.spend_counter_cache, COUNTER, 5.0_f64);
    assert_eq!(stored_spend(&resources).await, Decimal::from(5_i32));
    interaction_release(&resources)
        .release(&reservation())
        .await
        .unwrap();
    assert_eq!(stored_spend(&resources).await, Decimal::ZERO);
}

#[tokio::test]
async fn budget_interaction_release_leaves_a_finalized_reservation_alone() {
    let resources = settled_shared();
    seed_spend(&resources.spend_counter_cache, COUNTER, 5.0_f64);
    interaction_release(&resources)
        .release(&patched("finalized", Some("true")))
        .await
        .unwrap();
    assert_eq!(stored_spend(&resources).await, Decimal::from(5_i32));
}

#[tokio::test]
async fn budget_interaction_release_returns_the_settlement_error_unchanged() {
    let resources = runtime_shared();
    let error = interaction_release(&resources)
        .release(&reservation())
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        InteractionReleaseError::Settlement(SettlementError::Write(SpendWriteError::Layers(
            LayersError::Unavailable
        )))
    ));
}

#[tokio::test]
async fn budget_interaction_release_names_the_reservation_field_it_cannot_read() {
    let resources = settled_shared();
    seed_spend(&resources.spend_counter_cache, COUNTER, 5.0_f64);
    let error = interaction_release(&resources)
        .release(&patched("entries", None))
        .await
        .unwrap_err();
    assert!(matches!(
        &error,
        InteractionReleaseError::Reservation(ReservationPayloadError::Missing(field))
            if field == "entries"
    ));
    assert_eq!(
        error.to_string(),
        "the budget reservation field entries is missing"
    );
    assert_eq!(stored_spend(&resources).await, Decimal::from(5_i32));
}

#[test]
fn budget_reservation_handle_carries_every_field_of_the_record() {
    let mut map = patched("finalized", Some("true"));
    map.insert("callback_bound".to_owned(), Json::Bool(true));
    let handle = reservation_handle(&map).unwrap();
    let state = handle.0.lock().unwrap().clone();
    assert_eq!(
        state,
        ReservationState {
            reserved_cost: Decimal::from(5_i32),
            entries: vec![ReservationEntry {
                counter_key: Some(COUNTER.to_owned()),
                entity_type: CounterEntityType::User,
                entity_id: "u1".to_owned(),
                reserved_cost: Some(Decimal::from(5_i32)),
                applied_adjustment: Decimal::ZERO,
            }],
            finalized: true,
            callback_bound: true,
            input_cost: Decimal::new(15_i64, 1_u32),
        }
    );
}

#[rstest]
#[case::absent(
    r#"[{"entity_type": "team_member", "entity_id": "t1", "applied_adjustment": -2.5}]"#
)]
#[case::null(
    r#"[{"counter_key": null, "entity_type": "team_member", "entity_id": "t1", "reserved_cost": null, "applied_adjustment": -2.5}]"#
)]
fn budget_reservation_entry_without_optional_fields_keeps_them_unset(#[case] entries: &str) {
    let handle = reservation_handle(&patched("entries", Some(entries))).unwrap();
    let state = handle.0.lock().unwrap().clone();
    assert_eq!(
        state.entries,
        vec![ReservationEntry {
            counter_key: None,
            entity_type: CounterEntityType::TeamMember,
            entity_id: "t1".to_owned(),
            reserved_cost: None,
            applied_adjustment: Decimal::new(-25_i64, 1_u32),
        }]
    );
    assert!(!state.finalized);
    assert!(!state.callback_bound);
}

#[test]
fn budget_reservation_handle_reads_an_empty_entry_list() {
    let handle = reservation_handle(&patched("entries", Some("[]"))).unwrap();
    assert!(handle.0.lock().unwrap().entries.is_empty());
}

#[rstest]
#[case::reserved_cost_missing("reserved_cost", None, "reserved_cost is missing")]
#[case::input_cost_missing("input_cost", None, "input_cost is missing")]
#[case::finalized_missing("finalized", None, "finalized is missing")]
#[case::callback_bound_missing("callback_bound", None, "callback_bound is missing")]
#[case::entries_missing("entries", None, "entries is missing")]
#[case::reserved_cost_text("reserved_cost", Some(r#""5""#), "reserved_cost must be a number")]
#[case::input_cost_null("input_cost", Some("null"), "input_cost must be a number")]
#[case::finalized_number("finalized", Some("1"), "finalized must be a boolean")]
#[case::callback_bound_text(
    "callback_bound",
    Some(r#""false""#),
    "callback_bound must be a boolean"
)]
#[case::entries_object("entries", Some("{}"), "entries must be a list")]
#[case::entry_number("entries", Some("[1]"), "entries[0] must be an object")]
#[case::entity_type_missing(
    "entries",
    Some(r#"[{"entity_id": "u1", "applied_adjustment": 0}]"#),
    "entries[0].entity_type is missing"
)]
#[case::entity_type_number(
    "entries",
    Some(r#"[{"entity_type": 1, "entity_id": "u1", "applied_adjustment": 0}]"#),
    "entries[0].entity_type must be a string"
)]
#[case::entity_type_unknown(
    "entries",
    Some(r#"[{"entity_type": "Bogus", "entity_id": "u1", "applied_adjustment": 0}]"#),
    "entries[0].entity_type has unknown entity type Bogus"
)]
#[case::entity_id_missing(
    "entries",
    Some(r#"[{"entity_type": "User", "applied_adjustment": 0}]"#),
    "entries[0].entity_id is missing"
)]
#[case::entity_id_number(
    "entries",
    Some(r#"[{"entity_type": "User", "entity_id": 7, "applied_adjustment": 0}]"#),
    "entries[0].entity_id must be a string"
)]
#[case::counter_key_number(
    "entries",
    Some(
        r#"[{"counter_key": 7, "entity_type": "User", "entity_id": "u1", "applied_adjustment": 0}]"#
    ),
    "entries[0].counter_key must be a string"
)]
#[case::entry_reserved_cost_text(
    "entries",
    Some(
        r#"[{"entity_type": "User", "entity_id": "u1", "reserved_cost": "5", "applied_adjustment": 0}]"#
    ),
    "entries[0].reserved_cost must be a number"
)]
#[case::applied_adjustment_missing(
    "entries",
    Some(r#"[{"entity_type": "User", "entity_id": "u1"}]"#),
    "entries[0].applied_adjustment is missing"
)]
#[case::applied_adjustment_text(
    "entries",
    Some(r#"[{"entity_type": "User", "entity_id": "u1", "applied_adjustment": "0"}]"#),
    "entries[0].applied_adjustment must be a number"
)]
#[case::second_entry_is_indexed(
    "entries",
    Some(r#"[{"entity_type": "User", "entity_id": "u1", "applied_adjustment": 0}, 3]"#),
    "entries[1] must be an object"
)]
fn budget_reservation_handle_names_the_field_it_refuses(
    #[case] key: &str,
    #[case] value: Option<&str>,
    #[case] detail: &str,
) {
    let error = reservation_handle(&patched(key, value)).unwrap_err();
    assert_eq!(
        error.to_string(),
        format!("the budget reservation field {detail}")
    );
}

#[rstest]
#[case::reserved_cost("reserved_cost", "1e100", "reserved_cost")]
#[case::input_cost("input_cost", "1e100", "input_cost")]
#[case::entry_reserved_cost(
    "entries",
    r#"[{"entity_type": "User", "entity_id": "u1", "reserved_cost": 1e100, "applied_adjustment": 0}]"#,
    "entries[0].reserved_cost"
)]
#[case::applied_adjustment(
    "entries",
    r#"[{"entity_type": "User", "entity_id": "u1", "applied_adjustment": 1e100}]"#,
    "entries[0].applied_adjustment"
)]
fn budget_reservation_handle_refuses_a_number_that_is_not_a_decimal(
    #[case] key: &str,
    #[case] value: &str,
    #[case] field: &str,
) {
    let error = reservation_handle(&patched(key, Some(value))).unwrap_err();
    assert!(matches!(error, ReservationPayloadError::Decimal(..)));
    assert!(error.to_string().starts_with(&format!(
        "the budget reservation field {field} is not a decimal: "
    )));
}

#[rstest]
#[case::litellm_key("Key", Some(CounterEntityType::Key))]
#[case::litellm_team("Team", Some(CounterEntityType::Team))]
#[case::litellm_team_member("TeamMember", Some(CounterEntityType::TeamMember))]
#[case::litellm_user("User", Some(CounterEntityType::User))]
#[case::litellm_end_user("EndUser", Some(CounterEntityType::EndUser))]
#[case::litellm_tag("Tag", Some(CounterEntityType::Tag))]
#[case::litellm_access_group("Model access group", Some(CounterEntityType::ModelAccessGroup))]
#[case::litellm_organization("Organization", Some(CounterEntityType::Organization))]
#[case::litellm_project("Project", Some(CounterEntityType::Project))]
#[case::wire_key("key", Some(CounterEntityType::Key))]
#[case::wire_team("team", Some(CounterEntityType::Team))]
#[case::wire_team_member("team_member", Some(CounterEntityType::TeamMember))]
#[case::wire_user("user", Some(CounterEntityType::User))]
#[case::wire_end_user("end_user", Some(CounterEntityType::EndUser))]
#[case::wire_tag("tag", Some(CounterEntityType::Tag))]
#[case::wire_access_group("model_access_group", Some(CounterEntityType::ModelAccessGroup))]
#[case::wire_organization("organization", Some(CounterEntityType::Organization))]
#[case::wire_project("project", Some(CounterEntityType::Project))]
#[case::unknown("budget", None)]
#[case::empty("", None)]
fn budget_entity_type_reads_litellm_and_wire_names(
    #[case] name: &str,
    #[case] expected: Option<CounterEntityType>,
) {
    assert_eq!(entity_type(name), expected);
}
