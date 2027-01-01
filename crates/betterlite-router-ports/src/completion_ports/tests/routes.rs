use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::deployment_catalog::GroupAlias;
use betterlite_config::sections::fallback_plans::chains::FallbackTarget;
use betterlite_config::sections::routing_groups::{RoutingGroupSettings, RoutingGroupsSettings};
use betterlite_error::envelope::WireField;
use betterlite_error::rate_limit::{RateLimitCategory, RateLimitDimension};
use betterlite_models::decisions::Json;
use betterlite_router::deployment_catalog::types::CandidateView as _;
use betterlite_router::strategy_dispatch::service::StrategyDispatch;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_sdk::router_completion::ports::{DeploymentClients as _, Routing as _};
use betterlite_sdk::router_completion::types::{Deployment, RouterError, Selection};
use chrono::DateTime;
use indexmap::IndexMap;
use rstest::rstest;

use super::NO_ROUTER;
use super::support::{
    Absent, Cooldowns, chat_request, clients_over, entry, parts, routing_config, text,
    two_deployments, with_backup,
};
use crate::completion_ports::errors::{RETRY_SKIPPED, sdk_deployment};
use crate::completion_ports::routing::{RoutingAdapter, RoutingConfig};
use crate::completion_ports::routing_helpers::{RoutingView, routing_scope, skipped_ids};
use crate::proxy_router::router::ProxyRouter;

pub(crate) mod pre_routing_hook;

pub(super) async fn pick(
    router: Arc<ProxyRouter>,
    config: RoutingConfig,
    model: &str,
) -> Result<Deployment, RouterError> {
    let routing = RoutingAdapter {
        source: Arc::new(router),
        config: Arc::new(config),
    };
    let request = chat_request(model);
    let messages = request.get("messages").cloned().unwrap();
    routing
        .select(&Selection(model, &messages, None, &request, None, None))
        .await
}

pub(super) fn plain_config() -> RoutingConfig {
    routing_config(Vec::new(), Arc::new(Cooldowns::default()))
}

fn picked_id(deployment: &Deployment) -> Option<&Json> {
    deployment.model_info.get("id")
}

#[test]
fn provider_and_retry_candidates() {
    let router = two_deployments();
    let snapshot = router.catalog_snapshot();
    let view = RoutingView {
        tag_group: None,
        indexes: &router.indexes_snapshot(),
        router: &router,
        snapshot: &snapshot,
    };
    assert_eq!(
        view.inferred_provider("openai/gpt-4o").as_deref(),
        Some("openai")
    );
    assert_eq!(view.inferred_provider(""), None);
    let rows = view.filter_access_groups("chat", snapshot.models.clone(), None);
    assert_eq!(view.filter_reserved(rows, None).unwrap(), snapshot.models);
    let mut request = chat_request("chat");
    assert!(skipped_ids(&request, RETRY_SKIPPED).is_empty());
    request.insert(
        RETRY_SKIPPED.to_owned(),
        Json::List(vec![text("dep-a"), text("dep-b")]),
    );
    assert_eq!(skipped_ids(&request, RETRY_SKIPPED), ["dep-a", "dep-b"]);
}

// Router._common_checks_available_deployment: an unknown model is litellm.BadRequestError(model, llm_provider "")
#[tokio::test]
async fn unknown_model_is_a_bad_request() {
    let error = pick(two_deployments(), plain_config(), "missing")
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "You passed in model=missing. There are no healthy deployments for this model"
    );
    let metadata = error.class.metadata();
    assert_eq!(metadata.status_code, 400);
    assert_eq!(metadata.model.as_deref(), Some("missing"));
    assert_eq!(metadata.provider.as_deref(), Some(""));
}

// get_model_list falls back to the first "*" entry of router_settings.fallbacks for a model no group serves; a parameterized entry routes its model group (deviation)
#[rstest]
#[case::bare(r#""chat""#)]
#[case::parameterized(r#"{"model":"chat","api_base":"https://alt.example/v1"}"#)]
#[tokio::test]
async fn wildcard_default_fallback_routes_unknown_models(#[case] configured: &str) {
    let mut settings = parts(vec![
        entry("chat", "dep-a", "openai/gpt-4o"),
        entry("chat", "dep-b", "openai/gpt-4o-mini"),
    ]);
    let target = serde_json::from_str::<FallbackTarget>(configured).unwrap();
    settings.settings.fallbacks = vec![BTreeMap::from([(String::from("*"), vec![target])])];
    let router = Arc::new(ProxyRouter::build(settings).unwrap());
    let picked = pick(router, plain_config(), "missing").await.unwrap();
    assert_eq!(picked.model_name, "chat");
}

pub(super) fn group(name: &str, models: &[&str], strategy: &str) -> RoutingGroupSettings {
    RoutingGroupSettings {
        group_name: name.to_owned(),
        models: models.iter().map(|model| (*model).to_owned()).collect(),
        routing_strategy: strategy.to_owned(),
        routing_strategy_args: None,
        model_priorities: None,
    }
}

// a priority group routes its members' deployments, each stamped with its member's order, lowest first
#[tokio::test]
async fn priority_group_routes_its_members() {
    let entries = vec![
        entry("chat", "dep-a", "openai/gpt-4o"),
        entry("chat", "dep-b", "openai/gpt-4o-mini"),
        entry("backup", "dep-c", "openai/gpt-4.1"),
    ];
    let mut settings = parts(entries);
    let mut tiered = group("tiered", &["chat", "backup"], "priority");
    tiered.model_priorities = Some(BTreeMap::from([
        (String::from("backup"), 1_u64),
        (String::from("chat"), 2_u64),
    ]));
    settings.routing_groups = Some(Box::new(RoutingGroupsSettings {
        groups: vec![tiered],
    }));
    let router = Arc::new(ProxyRouter::build(settings).unwrap());
    let picked = pick(router, plain_config(), "tiered").await.unwrap();
    assert_eq!(picked_id(&picked), Some(&text("dep-c")));
}

// _replace_routing_groups: a model name or an alias shadows a group of that name, and membership still routes
#[rstest]
#[case::group("team", Some("team"))]
#[case::member("chat", Some("team"))]
#[case::alias("fast", None)]
fn group_scope_names_its_shadows(#[case] model: &str, #[case] routed: Option<&str>) {
    let mut settings = parts(vec![entry("chat", "dep-a", "openai/gpt-4o")]);
    settings.routing_groups = Some(Box::new(RoutingGroupsSettings {
        groups: vec![group("team", &["chat"], "simple-shuffle")],
    }));
    let alias = GroupAlias {
        model: String::from("chat"),
        hidden: false,
    };
    settings.model_group_alias = IndexMap::from([(String::from("fast"), alias)]);
    let router = ProxyRouter::build(settings).unwrap();
    let snapshot = router.catalog_snapshot();
    let aliases: BTreeMap<String, String> = router.model_group_aliases().into_iter().collect();
    let mut dispatch = StrategyDispatch::new(RoutingStrategy::SimpleShuffle, None).unwrap();
    let (groups, shadowing) = routing_scope(
        &router.indexes_snapshot(),
        &snapshot,
        &mut dispatch,
        &aliases,
    )
    .unwrap();
    let expected = BTreeSet::from([String::from("chat"), String::from("fast")]);
    assert_eq!(shadowing, expected);
    let route = groups.route(model, &shadowing);
    assert_eq!(route.map(|found| found.name.as_str()), routed);
}

// max_parallel_requests: a deployment at its limit raises litellm.RateLimitError, 429, llm_provider ""
#[rstest]
fn slot_over_the_limit_is_a_429(#[values(true, false)] explicit: bool) {
    let router = with_backup();
    let deployment = sdk_deployment(router.catalog_snapshot().models.first().unwrap());
    let request = chat_request("chat");
    let adapter = clients_over(Arc::new(router), Some(1));
    let held = adapter.slot(&deployment, &request).unwrap().unwrap();
    let Err(error) = adapter.slot(&deployment, &request) else {
        panic!("a second request over max_parallel_requests is refused");
    };
    let metadata = error.class.metadata();
    assert_eq!(metadata.status_code, 429);
    assert_eq!(
        metadata.error_type,
        WireField::Text(String::from("throttling_error"))
    );
    assert_eq!(
        metadata.rate_limit_category,
        Some(RateLimitCategory::LitellmRateLimit)
    );
    assert_eq!(
        metadata.rate_limit_dimension,
        Some(RateLimitDimension::ConcurrentRequests)
    );
    assert_eq!(metadata.model.as_deref(), Some("chat"));
    assert_eq!(metadata.provider.as_deref(), Some(""));
    if explicit {
        held.release();
    } else {
        drop(held);
    }
    adapter
        .slot(&deployment, &request)
        .unwrap()
        .unwrap()
        .release();
}

#[test]
fn slot_without_a_limit_or_router() {
    let router = with_backup();
    let deployment = sdk_deployment(router.catalog_snapshot().models.first().unwrap());
    let request = chat_request("chat");
    let unlimited = clients_over(Arc::new(router), None);
    assert!(matches!(unlimited.slot(&deployment, &request), Ok(None)));
    let absent = clients_over(Arc::new(Absent), Some(1));
    let Err(error) = absent.slot(&deployment, &request) else {
        panic!("a missing router cannot grant a slot");
    };
    assert_eq!(error.to_string(), NO_ROUTER);
}

#[rstest]
#[case::key(r#"{"models":["green"]}"#, "a")]
#[case::team(r#"{"team_models":["red"]}"#, "b")]
#[tokio::test]
async fn authenticated_grants_screen_candidates(#[case] auth: &str, #[case] expected: &str) {
    let rows = [("a", "green"), ("b", "red")].map(|(id, group)| {
        let mut row = entry("chat", id, "openai/gpt-4o");
        let priority = if id == expected { 2_u32 } else { 1_u32 };
        row.litellm_params.insert(
            "order".to_owned(),
            Json::Number(serde_json::Number::from(priority)),
        );
        row.model_info
            .insert("access_groups".to_owned(), Json::List(vec![text(group)]));
        row
    });
    let router = Arc::new(ProxyRouter::build(parts(Vec::from(rows))).unwrap());
    let adapter = RoutingAdapter {
        source: Arc::new(router),
        config: Arc::new(plain_config()),
    };
    let caller =
        UserAPIKeyAuth::construct(AuthInput::Dict(serde_json::from_str(auth).unwrap())).unwrap();
    let mut request = chat_request("chat");
    let messages = request["messages"].clone();
    let forged = if expected == "a" { "red" } else { "green" };
    let metadata = IndexMap::from([(
        "user_api_key_models".to_owned(),
        Json::List(vec![text(forged)]),
    )]);
    request.insert("metadata".to_owned(), Json::Object(metadata));
    let selection = Selection("chat", &messages, None, &request, Some(&caller), None);
    let result = adapter.select(&selection).await.unwrap();
    assert_eq!(picked_id(&result), Some(&text(expected)));
}

#[rstest]
#[case::group("team-chat")]
#[case::alias("alias")]
#[case::default_fallback("missing")]
#[tokio::test]
async fn reservation_uses_the_selection_clock_and_model(#[case] requested: &str) {
    let mut row = entry("team-chat", "only", "openai/gpt-4o");
    let window = r#"[{"start":"00:00","end":"00:30","timezone":"UTC","team_ids":["blue"]}]"#;
    row.model_info.insert(
        "access_windows".to_owned(),
        serde_json::from_str(window).unwrap(),
    );
    let mut settings = parts(vec![row]);
    let alias = GroupAlias {
        model: "team-chat".to_owned(),
        hidden: false,
    };
    settings.model_group_alias = IndexMap::from([("alias".to_owned(), alias)]);
    if requested == "missing" {
        let fallback = FallbackTarget::Model("team-chat".to_owned());
        settings.settings.fallbacks = vec![BTreeMap::from([("*".to_owned(), vec![fallback])])];
    }
    let router = Arc::new(ProxyRouter::build(settings).unwrap());
    let error = pick(Arc::clone(&router), plain_config(), requested)
        .await
        .unwrap_err();
    assert_eq!(error.class.metadata().status_code, 400);
    assert_eq!(error.class.metadata().model.as_deref(), Some(requested));
    assert_eq!(
        error.to_string(),
        "Deployment team-chat is reserved for another team until 00:30 UTC"
    );
    let mut later = plain_config();
    later.clock = Box::new(|| DateTime::from_timestamp_secs(1800).unwrap());
    let row_after = pick(router, later, requested).await.unwrap();
    assert_eq!(picked_id(&row_after), Some(&text("only")));
}
