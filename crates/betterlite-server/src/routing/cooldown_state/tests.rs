#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::routing_read_batch::{RequestReads, RoutingReadBatch};

use super::health_writer::health_writer;
use crate::health_cycle::ports::ProbeFailure;
use crate::routes::tests::state_for;

const CONFIG: &str = "model_list:
  - model_name: g
    litellm_params: {model: openai/gpt-4o}
    model_info: {id: dep-1}
  - model_name: g
    litellm_params: {model: openai/gpt-4o-mini}
    model_info: {id: dep-2}
router_settings:
  allowed_fails: 0
  cooldown_time: 7
general_settings:
  enable_health_check_routing: true
";

fn config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(CONFIG)
    .unwrap()
}

fn endpoint(model_id: &str) -> JsonObject {
    JsonObject::from([(String::from("model_id"), Json::Text(model_id.to_owned()))])
}

fn unauthorized() -> BTreeMap<String, ProbeFailure> {
    let failure = ProbeFailure {
        message: String::from("invalid api key"),
        status_code: 401,
        raw_request_typed_dict: None,
    };
    BTreeMap::from([(String::from("dep-1"), failure)])
}

#[tokio::test]
async fn health_writer_writes_the_runtime_cache_counters_and_cooldowns() {
    let loaded = config();
    let state = state_for(&loaded);
    let installed = state
        .shared
        .router
        .install_from_config(&loaded, false, RouterConstruction::default())
        .unwrap();
    assert!(installed);
    let writer = health_writer(&state).unwrap();
    writer
        .write(&[endpoint("dep-2")], &[endpoint("dep-1")], &unauthorized())
        .await;
    let runtime = state.token_limits.as_ref().unwrap();
    assert_eq!(
        runtime.health.unhealthy().await,
        BTreeSet::from([String::from("dep-1")])
    );
    assert_eq!(runtime.counters.failures_for_minute("dep-1"), 1);
    assert_eq!(runtime.counters.failures_for_minute("dep-2"), 0);
    let mut batch = RoutingReadBatch::default();
    let mut request = RequestReads::default();
    let pool = [String::from("dep-1"), String::from("dep-2")];
    let cooling = runtime
        .cooldowns
        .cooling_deployment_ids(&mut batch, &mut request, &pool)
        .await
        .unwrap();
    assert_eq!(cooling, vec![String::from("dep-1")]);
}

#[tokio::test]
async fn health_writer_over_an_empty_handle_writes_nothing() {
    let loaded = config();
    let state = state_for(&loaded);
    let writer = health_writer(&state).unwrap();
    writer
        .write(&[endpoint("dep-2")], &[endpoint("dep-1")], &unauthorized())
        .await;
    let runtime = state.token_limits.as_ref().unwrap();
    assert!(runtime.health.unhealthy().await.is_empty());
    assert_eq!(runtime.health.local_expiry(), None);
    assert_eq!(runtime.counters.failures_for_minute("dep-1"), 0);
}

#[test]
fn health_writer_needs_a_routing_runtime() {
    let loaded = config();
    let mut state = Arc::into_inner(state_for(&loaded)).unwrap();
    state.token_limits = None;
    assert!(health_writer(&state).is_none());
}
