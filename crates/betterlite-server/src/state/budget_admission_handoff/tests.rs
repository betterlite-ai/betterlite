#![cfg(test)]

use std::collections::BTreeMap;
use std::str::FromStr as _;
use std::sync::Arc;
use std::time::Duration;

use betterlite_auth::auth_cache::WriteOptions;
use betterlite_auth::auth_errors::conversion::{ClientFailure, as_proxy_exception};
use betterlite_auth::auth_model_budgets::end_user::EndUserParams;
use betterlite_auth::central_auth_checks::error::CentralChecksError;
use betterlite_auth::central_auth_checks::input::{CentralPolicyChecks as _, ReservationRequest};
use betterlite_auth::current_spend::BUDGET_UNVERIFIABLE_DETAIL;
use betterlite_auth::master_database_auth::ports::PresentedCredential;
use betterlite_auth::master_database_auth::{MasterDatabaseRequest, MasterOutcome};
use betterlite_auth::reservation_cost::EstimateRequest;
use betterlite_auth::reservation_counters::CounterInput;
use betterlite_auth::spend_reseed::cache::ReseedCache as _;
use betterlite_cache::backend::memory::MemoryCacheOps as _;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_redis_fixture::server::RedisFixture;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use chrono::Utc;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::SecretString;
use serde_json::Number;
use tokio_util::task::TaskTracker;

use super::RequestInputs;
use crate::auth::auth_identity::StageFailure;
use crate::auth::budget_admission_handoff::tests::token;
use crate::auth::central_auth_checks::facts::{RequestFacts, ReserveTargets, reserve};
use crate::auth::central_auth_checks::policy::tests::production_policy;
use crate::auth::master_database_auth::resolve;
use crate::budget_services::tests::support::{counter, redis_cache, services};
use crate::proxy_router::router::ProxyRouter;
use crate::proxy_router::tests::router_from_config;
use crate::routes::tests::{auth_state, state_for};
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;
use crate::state::auth_key_lookup::Slot as KeyLookup;
use crate::state::auth_key_lookup::tests::shared_config;
use crate::state::central_auth_checks::CentralPorts;
use crate::state::central_auth_checks::build::GatewayCache;

const CHAT_ROUTE: &str = "/v1/chat/completions";
const MASTER_SETTINGS: &str = "general_settings:\n  master_key: secret-master-key\n";
const FIRST_KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const SECOND_KEY: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
const GPT_4O_BODY: &str = r#"{"model":"gpt-4o","max_tokens":10}"#;
const CHAT_BODY: &str =
    r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hello"}],"max_tokens":10}"#;
const ORG_CACHE_KEY: &str = "org_id:org-1:with_budget";
const ORG_ROW: &str = r#"{"organization_id":"org-1","organization_alias":"Org One","budget_id":"b-1","spend":3.5,"created_by":"admin","updated_by":"admin","litellm_budget_table":{"max_budget":50.0}}"#;

fn config(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .expect("the test config loads")
}

fn group_config(group: &str) -> Config {
    config(&format!(
        "{MASTER_SETTINGS}model_list:\n  - model_name: {group}\n    litellm_params:\n      model: openai/gpt-4o\n"
    ))
}

// the config loader keeps no price or token limit model_info keys yet, so the router rows get them: 100 input tokens at 0.001 and 10 of 50 output tokens at 0.002 make 0.12
fn priced_router(config: &Config) -> ProxyRouter {
    let mut parts = RouterParts::from_config(config, false, RouterConstruction::default());
    for entry in &mut parts.entries {
        for (name, lexeme) in [
            ("input_cost_per_token", "0.001"),
            ("output_cost_per_token", "0.002"),
            ("max_input_tokens", "100"),
            ("max_output_tokens", "50"),
        ] {
            let number = Number::from_str(lexeme).expect("the price is a JSON number");
            entry
                .model_info
                .insert(name.to_owned(), Json::Number(number));
        }
    }
    ProxyRouter::build(parts).expect("the priced router builds")
}

// the routes' state over budget services whose settlement charges the shared spend counter cache
fn reserving_state(config: &Config) -> Arc<ServerState> {
    let executor = chat_executor(config, &BTreeMap::new(), StdRng::seed_from_u64(1))
        .expect("the chat executor builds");
    let mut values = shared(
        Arc::clone(&executor.model_cost),
        executor.client.clone(),
        BTreeMap::new(),
    )
    .expect("the shared values build");
    values.budget = Arc::new(services(&values.spend_counter_cache, true));
    Arc::new(ServerState::new(
        config,
        Arc::new(executor),
        Arc::new(values),
    ))
}

fn ports(state: &Arc<ServerState>) -> Arc<CentralPorts> {
    state
        .virtual_key_auth
        .central_ports
        .install(state, || None, &TaskTracker::new())
        .expect("the central ports build without a store")
}

// one request through reserve(), the call both the handoff and the central policy make, for a key with a 100 budget
async fn reserve_for(state: &Arc<ServerState>, key: &str, body_text: &str) {
    let central = ports(state);
    let body: JsonObject = serde_json::from_str(body_text).expect("the request body decodes");
    let empty = JsonObject::new();
    let facts = RequestFacts {
        state,
        body: &body,
        resolver: state.auth_request_models.resolver.as_ref(),
        route: CHAT_ROUTE,
        headers: &empty,
        query: &empty,
        catalog: None,
        release: None,
        reservation_counters: Some(central.reservation_counters.as_ref()),
        counter: None,
    };
    let mut auth = token(&format!(r#"{{"token":"{key}","max_budget":100.0}}"#));
    let targets = ReserveTargets {
        team: None,
        user: None,
        end_user: None,
        end_user_id: None,
    };
    reserve(&facts, &mut auth, false, targets)
        .await
        .expect("the reservation admits the request");
}

async fn key_spend(state: &ServerState, key: &str) -> Option<Decimal> {
    counter(
        &state.shared.spend_counter_cache,
        &format!("spend:key:{key}"),
    )
    .await
}

// A resolved key still goes through the hard budget check before the common checks can reserve.
async fn validate_key(state: &Arc<ServerState>) -> Result<MasterOutcome, StageFailure> {
    let master = SecretString::from("secret-master-key");
    let auth = token(&format!(
        r#"{{"token":"{FIRST_KEY}","max_budget":0.3201,"spend":0}}"#
    ));
    let request = MasterDatabaseRequest {
        presented: PresentedCredential::Text(SecretString::from("sk-target")),
        is_master_key_valid: false,
        resolved_token: Some(auth),
        request_data: serde_json::from_str(GPT_4O_BODY).unwrap(),
        route: CHAT_ROUTE.to_owned(),
        start_time: Utc::now().fixed_offset(),
        parent_otel_span: None,
        end_user_params: EndUserParams::default(),
        end_user_object: None,
    };
    resolve(state, None, request, &master).await
}

async fn key_denial(state: &Arc<ServerState>) -> ClientFailure {
    let Err(StageFailure::ResolvedKey(failure)) = validate_key(state).await else {
        panic!("expected virtual key validation to deny the request");
    };
    as_proxy_exception(&failure.source)
}

#[tokio::test]
async fn reservation_counters_key_validation_sees_the_previous_reservation() {
    let state = reserving_state(&shared_config());
    let first = validate_key(&state).await.unwrap();
    let body = serde_json::from_str(GPT_4O_BODY).unwrap();
    production_policy(&state)
        .reservation(ReservationRequest {
            route: CHAT_ROUTE,
            body: &body,
            token: first.token,
            team: None,
            user: None,
            end_user_id: None,
            end_user: None,
            skip_budget_checks: false,
        })
        .await
        .unwrap();
    assert_eq!(
        key_spend(&state, FIRST_KEY).await,
        Some(Decimal::new(3201, 4))
    );
    let denied = key_denial(&state).await;
    assert_eq!(denied.exception().code, "422");
    assert_eq!(denied.exception().error_type, "budget_exceeded");
    assert!(denied.exception().message.contains("Current cost: 0.3201"));
}

#[tokio::test]
async fn reservation_counters_key_validation_preserves_invalid_spend_errors() {
    let state = reserving_state(&shared_config());
    state
        .shared
        .spend_counter_cache
        .in_memory_cache
        .set_cache(
            &format!("spend:key:{FIRST_KEY}"),
            CacheValue::Text(r#""invalid""#.to_owned()),
            None,
        )
        .unwrap();
    let denied = key_denial(&state).await;
    assert_eq!(denied.exception().code, "401");
    assert!(
        denied
            .exception()
            .message
            .contains("does not fit a decimal spend")
    );
}

#[tokio::test]
async fn reservation_disabled_without_settlement_preserves_unverifiable_spend() {
    let state = state_for(&shared_config());
    let denied = key_denial(&state).await;
    assert_eq!(denied.exception().code, "503");
    assert_eq!(denied.exception().message, BUDGET_UNVERIFIABLE_DETAIL);
}

#[tokio::test]
async fn reservation_disabled_strict_key_validation_requires_verified_spend() {
    let mut settings = shared_config();
    settings
        .sections
        .budget_admission_handoff
        .disable_budget_reservation = true;
    settings
        .sections
        .current_spend
        .fail_closed_budget_enforcement = true;
    let state = reserving_state(&settings);
    let cache = &state.shared.spend_counter_cache;
    let key = format!("spend:key:{FIRST_KEY}");
    cache.memory_set(&key, Decimal::new(1, 1)).await.unwrap();
    let denied = key_denial(&state).await;
    assert_eq!(denied.exception().code, "503");
    assert_eq!(denied.exception().message, BUDGET_UNVERIFIABLE_DETAIL);
    cache
        .memory_set(&format!("spend_db_floor:{key}"), Decimal::new(2, 1))
        .await
        .unwrap();
    validate_key(&state).await.unwrap();
    assert_eq!(key_spend(&state, FIRST_KEY).await, Some(Decimal::new(2, 1)));
}

#[tokio::test]
async fn reservation_router_group_prices_the_estimate() {
    let config = group_config("priced-group");
    let state = reserving_state(&config);
    assert!(state.shared.router.install(priced_router(&config)));
    reserve_for(
        &state,
        FIRST_KEY,
        r#"{"model":"priced-group","max_tokens":10}"#,
    )
    .await;
    assert_eq!(
        key_spend(&state, FIRST_KEY).await,
        Some(Decimal::new(12, 2))
    );
}

// 128000 input tokens at 0.0000025 and 10 output tokens at 0.00001, bundled gpt-4o's prices
#[tokio::test]
async fn reservation_router_without_the_group_prices_the_cost_map() {
    let chat_config = config(&format!(
        "{MASTER_SETTINGS}model_list:\n  - model_name: chat-group\n    litellm_params:\n      model: openai/gpt-4o-mini\n"
    ));
    let state = reserving_state(&chat_config);
    assert!(
        state
            .shared
            .router
            .install(router_from_config(&chat_config, false))
    );
    reserve_for(&state, FIRST_KEY, GPT_4O_BODY).await;
    assert_eq!(
        key_spend(&state, FIRST_KEY).await,
        Some(Decimal::new(3201, 4))
    );
}

#[tokio::test]
async fn reservation_router_installed_later_prices_the_next_request() {
    let state = reserving_state(&config(MASTER_SETTINGS));
    assert!(state.shared.router_views.current().is_none());
    reserve_for(&state, FIRST_KEY, GPT_4O_BODY).await;
    assert_eq!(
        key_spend(&state, FIRST_KEY).await,
        Some(Decimal::new(3201, 4))
    );
    let later = priced_router(&group_config("gpt-4o"));
    assert!(state.shared.router.install(later));
    reserve_for(&state, SECOND_KEY, GPT_4O_BODY).await;
    assert_eq!(
        key_spend(&state, SECOND_KEY).await,
        Some(Decimal::new(12, 2))
    );
}

#[tokio::test]
async fn reservation_router_keeps_one_view_from_count_to_input_cost() {
    let state = reserving_state(&config(MASTER_SETTINGS));
    let central = ports(&state);
    let calls = state.chat_calls().unwrap();
    let parts = state.budget_admission_handoff.reservation.as_ref().unwrap();
    let inputs = RequestInputs {
        counters: central.reservation_counters.as_ref(),
        counter: Some(&calls.counter),
        lookup: Some(&state.cost_service.service.as_ref().unwrap().lookup),
        catalog: None,
        decoders: state.auth_request_models.resolver.decoders.as_ref(),
    };
    let body =
        serde_json::from_str(r#"{"model":"gpt-4o","prompt":"hello","max_tokens":10}"#).unwrap();
    let estimate = EstimateRequest {
        body: &body,
        route: "/v1/completions",
    };
    let request = parts.request(inputs);
    let costs = request.services().costs;
    let counts = costs.input_tokens(&estimate).await.unwrap();
    assert_eq!(counts.get("gpt-4o"), Some(&1_usize));
    let maximum = costs.max_cost(&estimate, Some(&counts)).await.unwrap();
    assert_eq!(maximum, Some(Decimal::new(1_025, 7)));
    let later = priced_router(&group_config("gpt-4o"));
    assert!(state.shared.router.install(later));
    let floor = costs.input_cost(&estimate, Some(&counts)).await.unwrap();
    assert_eq!(floor, Some(Decimal::new(25, 7)));
    let next = parts.request(inputs);
    let next_costs = next.services().costs;
    assert_eq!(
        next_costs.input_cost(&estimate, None).await.unwrap(),
        Some(Decimal::new(1, 3))
    );
    assert_eq!(
        next_costs.max_cost(&estimate, None).await.unwrap(),
        Some(Decimal::new(21, 3))
    );
}

#[tokio::test]
async fn reservation_counters_strict_user_refusal_rolls_back_both_charges() {
    let state = reserving_state(&config(&format!(
        "{MASTER_SETTINGS}  fail_closed_budget_enforcement: true\n"
    )));
    let mut policy = production_policy(&state);
    let release = ReservationSlot::default();
    policy.release = Some(release.clone());
    let body = serde_json::from_str(GPT_4O_BODY).unwrap();
    let user = serde_json::from_str(r#"{"user_id":"owner","max_budget":0.1}"#).unwrap();
    let auth = token(&format!(
        r#"{{"token":"{FIRST_KEY}","user_id":"owner","max_budget":10}}"#
    ));
    let result = policy
        .reservation(ReservationRequest {
            route: CHAT_ROUTE,
            body: &body,
            token: auth,
            team: None,
            user: Some(&user),
            end_user_id: None,
            end_user: None,
            skip_budget_checks: false,
        })
        .await;
    let Err(CentralChecksError::Proxy(error)) = result else {
        panic!("the user budget must reject the estimate after charging the key");
    };
    assert_eq!(error.code, "422");
    assert_eq!(error.error_type, "budget_exceeded");
    assert_eq!(error.param, None);
    assert!(error.message.contains("User=owner"));
    assert!(error.message.contains("Estimated request cost: 0.3201"));
    assert!(release.0.lock().unwrap().is_none());
    assert_eq!(key_spend(&state, FIRST_KEY).await, Some(Decimal::ZERO));
    let spend = counter(&state.shared.spend_counter_cache, "spend:user:owner").await;
    assert_eq!(spend, Some(Decimal::ZERO));
}

#[tokio::test]
async fn reservation_counters_throttling_refunds_only_the_key_on_a_team_request() {
    let state = reserving_state(&config(&format!(
        "{MASTER_SETTINGS}  apply_user_budget_to_team_keys: true\n  fail_closed_budget_enforcement: true\n\
         litellm_settings:\n  budget_exceeded_throttle_percentage: 0.5\n"
    )));
    let mut policy = production_policy(&state);
    policy.counter = Some(Arc::clone(&state.chat_calls().unwrap().counter));
    let release = ReservationSlot::default();
    policy.release = Some(release.clone());
    let body = serde_json::from_str(CHAT_BODY).unwrap();
    let user = serde_json::from_str(r#"{"user_id":"owner","max_budget":10}"#).unwrap();
    let team = serde_json::from_str(r#"{"team_id":"ops"}"#).unwrap();
    let auth = token(&format!(
        r#"{{"token":"{FIRST_KEY}","user_id":"owner","team_id":"ops","max_budget":0.0001,
            "rpm_limit":10,"metadata":{{"throttle_on_budget_exceeded":true}}}}"#
    ));
    policy
        .reservation(ReservationRequest {
            route: CHAT_ROUTE,
            body: &body,
            token: auth,
            team: Some(&team),
            user: Some(&user),
            end_user_id: None,
            end_user: None,
            skip_budget_checks: false,
        })
        .await
        .unwrap();
    assert_eq!(key_spend(&state, FIRST_KEY).await, Some(Decimal::ZERO));
    let spend = counter(&state.shared.spend_counter_cache, "spend:user:owner").await;
    assert_eq!(spend, Some(Decimal::new(12, 5)));
    let handle = release.0.lock().unwrap().take().unwrap();
    let held = handle.0.lock().unwrap();
    assert_eq!(held.input_cost, Decimal::new(2, 5));
    assert_eq!(held.reserved_cost, Decimal::new(12, 5));
    let [entry] = held.entries.as_slice() else {
        panic!("only the owner's reservation remains");
    };
    assert_eq!(entry.counter_key.as_deref(), Some("spend:user:owner"));
}

#[tokio::test]
async fn reservation_disabled_builds_no_parts_and_charges_nothing() {
    let state = reserving_state(&config(&format!(
        "{MASTER_SETTINGS}  disable_budget_reservation: true\n"
    )));
    assert!(state.budget_admission_handoff.reservation.is_none());
    reserve_for(&state, FIRST_KEY, GPT_4O_BODY).await;
    assert_eq!(key_spend(&state, FIRST_KEY).await, None);
}

#[tokio::test]
async fn reservation_disabled_without_settlement_leaves_the_key_uncharged() {
    let state = state_for(&config(MASTER_SETTINGS));
    assert!(state.shared.budget.reservations().is_none());
    assert!(state.budget_admission_handoff.reservation.is_none());
    reserve_for(&state, FIRST_KEY, GPT_4O_BODY).await;
    assert_eq!(key_spend(&state, FIRST_KEY).await, None);
}

// the cache an org row sits in: the one the central checks write, or the shared settlement source cache
#[derive(Clone, Copy, Debug)]
enum RowCache {
    Central,
    Shared,
}

fn cache_row(cache: &GatewayCache, key: &str, row: &str) {
    let value: Json = serde_json::from_str(row).unwrap();
    cache
        .set(Some(key), &value, WriteOptions::default())
        .unwrap();
}

#[rstest]
#[case::central_checks_cache(RowCache::Central, &["spend:org:org-1"])]
#[case::shared_auth_cache(RowCache::Shared, &[])]
#[tokio::test]
async fn reservation_counters_read_the_central_checks_cache(
    #[case] row_cache: RowCache,
    #[case] expected: &[&str],
) {
    let state = auth_state(&shared_config());
    assert!(KeyLookup::install(&state).await.is_some());
    let composed = KeyLookup::composed(&state.auth_key_lookup).expect("the key lookup composes");
    let central = ports(&state);
    let cache = match row_cache {
        RowCache::Central => &composed.cache,
        RowCache::Shared => &state.shared.auth_cache,
    };
    cache_row(cache, ORG_CACHE_KEY, ORG_ROW);
    let auth = token(&format!(r#"{{"token":"{FIRST_KEY}","org_id":"org-1"}}"#));
    let input = CounterInput {
        token: &auth,
        team: None,
        user: None,
        end_user_id: None,
        end_user: None,
        tag_names: &[],
        apply_user_budget_to_team_keys: false,
    };
    let counters = central
        .reservation_counters
        .counters(&input)
        .await
        .expect("the counter list reads");
    let keys: Vec<&str> = counters
        .iter()
        .map(|budget| budget.counter_key.as_str())
        .collect();
    assert_eq!(keys, expected);
}

#[tokio::test]
async fn reservation_counters_include_cached_membership_and_project_spend() {
    let state = auth_state(&shared_config());
    assert!(KeyLookup::install(&state).await.is_some());
    let composed = KeyLookup::composed(&state.auth_key_lookup).unwrap();
    let central = ports(&state);
    cache_row(
        &composed.cache,
        "team_membership:owner:ops",
        r#"{"user_id":"owner","team_id":"ops","spend":3,"litellm_budget_table":{"max_budget":7}}"#,
    );
    cache_row(
        &composed.cache,
        "project_id:p1",
        r#"{"project_id":"p1","spend":5,"litellm_budget_table":{"max_budget":15}}"#,
    );
    let auth = token(r#"{"user_id":"owner","project_id":"p1"}"#);
    let team = serde_json::from_str(r#"{"team_id":"ops"}"#).unwrap();
    let user = serde_json::from_str(r#"{"user_id":"owner"}"#).unwrap();
    let input = CounterInput {
        token: &auth,
        team: Some(&team),
        user: Some(&user),
        end_user_id: None,
        end_user: None,
        tag_names: &[],
        apply_user_budget_to_team_keys: false,
    };
    let rows = central.reservation_counters.counters(&input).await.unwrap();
    let [member, project] = rows.as_slice() else {
        panic!("the team member and project have budgets");
    };
    assert_eq!(member.counter_key, "spend:team_member:owner:ops");
    assert_eq!(member.max_budget, Decimal::from(7_i32));
    assert_eq!(member.fallback_spend, Decimal::from(3_i32));
    assert_eq!(project.counter_key, "spend:project:p1");
    assert_eq!(project.max_budget, Decimal::from(15_i32));
    assert_eq!(project.fallback_spend, Decimal::from(5_i32));
}

#[tokio::test]
async fn reservation_lease_follows_the_redis_tier_at_reservation_time() {
    let state = reserving_state(&config(&format!(
        "{MASTER_SETTINGS}litellm_settings:\n  request_timeout: 92.5\n"
    )));
    let central = ports(&state);
    let parts = state
        .budget_admission_handoff
        .reservation
        .as_deref()
        .expect("the slot holds reservation parts");
    let inputs = RequestInputs {
        counters: central.reservation_counters.as_ref(),
        counter: None,
        lookup: None,
        catalog: None,
        decoders: state.auth_request_models.resolver.decoders.as_ref(),
    };
    let first = parts.request(inputs);
    assert!(first.services().renewal.is_none());
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    state
        .shared
        .spend_counter_cache
        .attach_redis_cache(Some(redis_cache(&fixture).await), None);
    assert!(first.services().renewal.is_none());
    let next = parts.request(inputs);
    let renewal = next.services().renewal.unwrap();
    assert_eq!(renewal.redis_default_ttl, 60);
    assert_eq!(renewal.request_timeout, Duration::from_millis(92_500));
}
