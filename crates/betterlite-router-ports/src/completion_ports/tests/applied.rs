use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_router::model_catalog_lookup::alias::AliasTarget;
use betterlite_router::router_runtime_settings::applied::AppliedSettings;
use betterlite_router::routing_groups::index::RoutingGroupIndex;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::FallbackRuns as _;
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, FallbackRun, RouterChains, RouterError,
};
use serde_json::Number;

use super::routes::{pick, plain_config};
use super::support::{
    Absent, Services, chat_request, cooled_walk, lock, server_error, two_deployments,
};
use crate::completion_ports::fallbacks::FallbacksAdapter;
use crate::proxy_router::indexes::RouterIndexes;
use crate::proxy_router::router::ProxyRouter;

// what update_settings would publish for these pairs, swapped into the router the way the database sync does
pub(crate) fn install_applied(router: &ProxyRouter, entries: &[(&str, &str)]) {
    let values: BTreeMap<String, JsonValue> = entries
        .iter()
        .map(|(key, value)| ((*key).to_owned(), serde_json::from_str(value).unwrap()))
        .collect();
    let applied = AppliedSettings::from_values(&values).unwrap();
    *router.applied.write().unwrap() = Arc::new(applied);
}

#[derive(Default)]
struct AlwaysDown {
    seen: Mutex<Vec<RequestMap>>,
}

#[async_trait]
impl AsyncAttempt for AlwaysDown {
    async fn call(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        lock(&self.seen).push(request);
        Err(RouterError::from(server_error()))
    }
}

fn bare_run() -> FallbackRun {
    FallbackRun {
        request: chat_request("chat"),
        fallbacks: Json::Null,
        context_window_fallbacks: Json::Null,
        content_policy_fallbacks: Json::Null,
        include_fallback_errors: false,
        caller: None,
    }
}

async fn attempts_with(entries: &[(&str, &str)]) -> usize {
    let router = two_deployments();
    install_applied(&router, entries);
    let attempt = Arc::new(AlwaysDown::default());
    let handed: Arc<dyn AsyncAttempt> = Arc::<AlwaysDown>::clone(&attempt);
    let answer = cooled_walk(router, Arc::new(Services))
        .run(Box::new(bare_run()), handed)
        .await;
    assert!(answer.is_err());
    lock(&attempt.seen).len()
}

#[tokio::test]
async fn applied_num_retries_replace_the_constructor_value() {
    assert_eq!(attempts_with(&[]).await, 2);
    assert_eq!(attempts_with(&[("num_retries", "3")]).await, 4);
    assert_eq!(attempts_with(&[("num_retries", "0")]).await, 1);
}

#[tokio::test]
async fn applied_num_retries_lose_to_the_request_value() {
    let router = two_deployments();
    install_applied(&router, &[("num_retries", "3")]);
    let attempt = Arc::new(AlwaysDown::default());
    let handed: Arc<dyn AsyncAttempt> = Arc::<AlwaysDown>::clone(&attempt);
    let mut run = bare_run();
    run.request.insert(
        String::from("num_retries"),
        Json::Number(Number::from(0_i64)),
    );
    let answer = cooled_walk(router, Arc::new(Services))
        .run(Box::new(run), handed)
        .await;
    assert!(answer.is_err());
    assert_eq!(lock(&attempt.seen).len(), 1);
}

#[test]
fn applied_router_chains_answer_the_applied_chains() {
    let router = two_deployments();
    let walk = cooled_walk(Arc::clone(&router), Arc::new(Services));
    assert_eq!(walk.router_chains(), RouterChains::default());
    install_applied(
        &router,
        &[
            ("fallbacks", r#"[{"chat":["backup"]}]"#),
            ("context_window_fallbacks", "null"),
        ],
    );
    let chains = walk.router_chains();
    let expected: Json = serde_json::from_str(r#"[{"chat":["backup"]}]"#).unwrap();
    assert_eq!(chains.fallbacks, Some(expected));
    assert_eq!(chains.context_window_fallbacks, Some(Json::Null));
}

#[test]
fn applied_router_chains_are_empty_without_a_router() {
    let walk = FallbacksAdapter {
        source: Arc::new(Absent),
        config: cooled_walk(two_deployments(), Arc::new(Services)).config,
    };
    assert_eq!(walk.router_chains(), RouterChains::default());
}

// the routing port reads the router's aliases on every pick, so an alias the settings sync swaps in routes at once
#[tokio::test]
async fn indexes_route_an_alias_added_at_runtime_to_its_group() {
    let router = two_deployments();
    assert!(
        pick(Arc::clone(&router), plain_config(), "fast")
            .await
            .is_err()
    );
    let mut aliases = router.indexes_snapshot().aliases.clone();
    aliases.insert(
        String::from("fast"),
        AliasTarget::Name(String::from("chat")),
    );
    let swapped = RouterIndexes {
        aliases,
        routing_groups: RoutingGroupIndex::default(),
    };
    *router.indexes.write().unwrap() = Arc::new(swapped);
    let picked = pick(router, plain_config(), "fast").await.unwrap();
    assert_eq!(picked.model_name, "chat");
}
