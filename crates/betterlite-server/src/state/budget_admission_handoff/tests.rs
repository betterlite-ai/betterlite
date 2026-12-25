#![cfg(test)]

use std::collections::BTreeMap;
use std::str::FromStr as _;
use std::sync::Arc;

use betterlite_auth::auth_cache::WriteOptions;
use betterlite_auth::reservation_counters::CounterInput;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_redis_fixture::server::RedisFixture;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use rust_decimal::Decimal;
use serde_json::Number;
use tokio_util::task::TaskTracker;

use super::{RequestInputs, ReservationParts};
use crate::auth::budget_admission_handoff::tests::token;
use crate::auth::central_auth_checks::facts::{RequestFacts, ReserveTargets, reserve};
use crate::budget_services::tests::support::{counter, redis_cache, services};
use crate::proxy_router::router::ProxyRouter;
use crate::proxy_router::tests::router_from_config;
use crate::routes::tests::state_for;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;
use crate::state::auth_key_lookup::Slot as KeyLookup;
use crate::state::auth_key_lookup::tests::shared_config;
use crate::state::central_auth_checks::CentralPorts;

const CHAT_ROUTE: &str = "/v1/chat/completions";
const MASTER_SETTINGS: &str = "general_settings:\n  master_key: secret-master-key\n";
const FIRST_KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const SECOND_KEY: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
const GPT_4O_BODY: &str = r#"{"model":"gpt-4o","max_tokens":10}"#;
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
        Arc::clone(&executor.bundled_catalog),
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
async fn reservation_disabled_builds_no_parts_and_charges_nothing() {
    let state = reserving_state(&config(&format!(
        "{MASTER_SETTINGS}  disable_budget_reservation: true\n"
    )));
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

#[rstest]
#[case::central_checks_cache(RowCache::Central, &["spend:org:org-1"])]
#[case::shared_auth_cache(RowCache::Shared, &[])]
#[tokio::test]
async fn reservation_counters_read_the_central_checks_cache(
    #[case] row_cache: RowCache,
    #[case] expected: &[&str],
) {
    let state = state_for(&shared_config());
    assert!(KeyLookup::install(&state).await.is_some());
    let composed = KeyLookup::composed(&state.auth_key_lookup).expect("the key lookup composes");
    let central = ports(&state);
    let org: Json = serde_json::from_str(ORG_ROW).expect("the org row decodes");
    let options = WriteOptions::default();
    match row_cache {
        RowCache::Central => composed.cache.set(Some(ORG_CACHE_KEY), &org, options),
        RowCache::Shared => state
            .shared
            .auth_cache
            .set(Some(ORG_CACHE_KEY), &org, options),
    }
    .expect("the org row is cached");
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

// the renewal one request's services carry; the timer itself is never awaited
fn lease_ttl(parts: &ReservationParts, state: &ServerState, central: &CentralPorts) -> Option<i64> {
    let reservation = parts.request(RequestInputs {
        counters: central.reservation_counters.as_ref(),
        counter: None,
        lookup: None,
        catalog: None,
        decoders: state.auth_request_models.resolver.decoders.as_ref(),
    });
    reservation
        .services()
        .renewal
        .map(|renewal| renewal.redis_default_ttl)
}

#[tokio::test]
async fn reservation_lease_follows_the_redis_tier_at_reservation_time() {
    let state = reserving_state(&config(MASTER_SETTINGS));
    let central = ports(&state);
    let parts = state
        .budget_admission_handoff
        .reservation
        .as_deref()
        .expect("the slot holds reservation parts");
    assert_eq!(lease_ttl(parts, &state, &central), None);
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    state
        .shared
        .spend_counter_cache
        .attach_redis_cache(Some(redis_cache(&fixture).await), None);
    assert_eq!(lease_ttl(parts, &state, &central), Some(60_i64));
}
