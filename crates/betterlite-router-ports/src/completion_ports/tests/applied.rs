use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_router::router_runtime_settings::applied::AppliedSettings;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::{FallbackRuns as _, Routing as _};
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, FallbackRun, RouterChains, RouterError, Selection,
};
use serde_json::Number;

use super::support::{
    Absent, Services, chat_request, cooled_walk, entry, lock, parts, server_error, text,
    two_deployments,
};
use crate::completion_ports::fallbacks::FallbacksAdapter;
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

#[tokio::test]
async fn applied_flags_route_only_the_matching_prefixed_tag() {
    let mut east = entry("chat", "dep-a", "openai/gpt-4o");
    east.litellm_params
        .insert(String::from("tags"), Json::List(vec![text("east")]));
    let mut west = entry("chat", "dep-b", "openai/gpt-4o-mini");
    west.litellm_params
        .insert(String::from("tags"), Json::List(vec![text("west")]));
    let router = Arc::new(ProxyRouter::build(parts(vec![east, west])).unwrap());
    let routing = super::adapter(Arc::clone(&router));
    let mut request = chat_request("chat");
    request.insert(
        String::from("metadata"),
        serde_json::from_str(r#"{"tags":["route:east"]}"#).unwrap(),
    );
    let messages = request.get("messages").unwrap();
    let selection = Selection("chat", messages, None, &request, None, None);
    routing.select(&selection).await.unwrap();
    install_applied(&router, &[("enable_tag_filtering", "true")]);
    routing.select(&selection).await.unwrap_err();
    install_applied(
        &router,
        &[
            ("enable_tag_filtering", "true"),
            ("tag_routing_prefix", r#""route:""#),
        ],
    );
    let chosen = routing.select(&selection).await.unwrap();
    assert_eq!(chosen.model_info.get("id"), Some(&text("dep-a")));
    install_applied(&router, &[("enable_tag_filtering", "false")]);
    routing.select(&selection).await.unwrap();
}
