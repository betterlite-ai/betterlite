use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_router::model_catalog_lookup::alias::AliasTarget;
use betterlite_router::router_runtime_settings::applied::AppliedSettings;
use betterlite_router::weighted_failover::EXCLUDED_DEPLOYMENT_IDS;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::{FallbackRuns as _, Routing as _};
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, Deployment, FallbackRun, RouterChains, RouterError, Selection,
};
use indexmap::IndexMap;
use serde_json::Number;

use super::routes::{pick, plain_config};
use super::support::{
    Absent, Services, chat_request, cooled_walk, entry, lock, parts, server_error, two_deployments,
};
use crate::completion_ports::fallbacks::FallbacksAdapter;
use crate::completion_ports::routing::RoutingAdapter;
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
    // the deployment every failure names, the one a weighted failover leaves out of its re-pick
    failed_on: Option<&'static str>,
    seen: Mutex<Vec<RequestMap>>,
}

#[async_trait]
impl AsyncAttempt for AlwaysDown {
    async fn call(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        lock(&self.seen).push(request);
        let mut error = RouterError::from(server_error());
        error.failed_deployment_id = self.failed_on.map(str::to_owned);
        Err(error)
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

// every request the walk handed its attempts, under the applied pairs
async fn walked_requests(
    entries: &[(&str, &str)],
    failed_on: Option<&'static str>,
) -> Vec<RequestMap> {
    let router = two_deployments();
    install_applied(&router, entries);
    let attempt = Arc::new(AlwaysDown {
        failed_on,
        seen: Mutex::default(),
    });
    let handed: Arc<dyn AsyncAttempt> = Arc::<AlwaysDown>::clone(&attempt);
    let answer = cooled_walk(router, Arc::new(Services))
        .run(Box::new(bare_run()), handed)
        .await;
    assert!(answer.is_err());
    lock(&attempt.seen).clone()
}

#[tokio::test]
async fn applied_num_retries_replace_the_constructor_value() {
    assert_eq!(walked_requests(&[], None).await.len(), 2);
    let retried = walked_requests(&[("num_retries", "3")], None).await;
    assert_eq!(retried.len(), 4);
    assert_eq!(
        walked_requests(&[("num_retries", "0")], None).await.len(),
        1
    );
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
    pick(Arc::clone(&router), plain_config(), "fast")
        .await
        .unwrap_err();
    let current = router.indexes_snapshot();
    let mut aliases = current.aliases.clone();
    aliases.insert(
        String::from("fast"),
        AliasTarget::Name(String::from("chat")),
    );
    let swapped = RouterIndexes {
        aliases,
        routing_groups: current.routing_groups.clone(),
    };
    *router.indexes.write().unwrap() = Arc::new(swapped);
    let picked = pick(router, plain_config(), "fast").await.unwrap();
    assert_eq!(picked.model_name, "chat");
}

fn text_list(value: &str) -> Json {
    Json::List(vec![Json::Text(value.to_owned())])
}

// chat's two deployments, one tagged paid and one free
fn tagged_router() -> Arc<ProxyRouter> {
    let mut paid = entry("chat", "dep-a", "openai/gpt-4o");
    paid.litellm_params
        .insert(String::from("tags"), text_list("paid"));
    let mut free = entry("chat", "dep-b", "openai/gpt-4o-mini");
    free.litellm_params
        .insert(String::from("tags"), text_list("free"));
    Arc::new(ProxyRouter::build(parts(vec![paid, free])).unwrap())
}

// one pick of chat for a request whose metadata carries the tag route:paid
async fn tagged_pick(router: &Arc<ProxyRouter>) -> Result<Deployment, RouterError> {
    let routing = RoutingAdapter {
        source: Arc::new(Arc::clone(router)),
        config: Arc::new(plain_config()),
    };
    let mut request = chat_request("chat");
    let metadata = IndexMap::from([(String::from("tags"), text_list("route:paid"))]);
    request.insert(String::from("metadata"), Json::Object(metadata));
    let messages = request.get("messages").cloned().unwrap();
    routing
        .select(&Selection("chat", &messages, None, &request, None, None))
        .await
}

// get_deployments_for_tag reads enable_tag_filtering and tag_routing_prefix off the router on every pick
#[tokio::test]
async fn applied_flags_drive_the_tag_filter_of_the_next_pick() {
    let router = tagged_router();
    tagged_pick(&router).await.unwrap();
    install_applied(&router, &[("enable_tag_filtering", "true")]);
    tagged_pick(&router).await.unwrap_err();
    install_applied(
        &router,
        &[
            ("enable_tag_filtering", "true"),
            ("tag_routing_prefix", r#""route:""#),
        ],
    );
    let picked = tagged_pick(&router).await.unwrap();
    assert_eq!(
        picked.model_info.get("id"),
        Some(&Json::Text(String::from("dep-a")))
    );
}

// _maybe_run_weighted_failover runs once update_settings turns enable_weighted_failover on
#[tokio::test]
async fn applied_flags_turn_on_the_weighted_failover_of_the_fallback_successor() {
    let unflagged = walked_requests(&[], Some("dep-a")).await;
    assert!(
        unflagged
            .iter()
            .all(|request| !request.contains_key(EXCLUDED_DEPLOYMENT_IDS))
    );
    let flagged = walked_requests(&[("enable_weighted_failover", "true")], Some("dep-a")).await;
    let excluded: Vec<&Json> = flagged
        .iter()
        .filter_map(|request| request.get(EXCLUDED_DEPLOYMENT_IDS))
        .collect();
    assert!(!excluded.is_empty());
    assert!(excluded.iter().all(|ids| **ids == text_list("dep-a")));
}
