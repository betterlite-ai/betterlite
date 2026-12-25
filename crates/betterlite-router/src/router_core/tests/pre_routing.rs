use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_prompts::message_content::Message;
use serde_json::from_str;

use super::support::{
    Fixture, NoServices, Providers, RequestSetup, deployment, number, object, picked, run_route,
    seeded, text,
};
use crate::automatic_router_pipeline::HookCall;
use crate::automatic_router_pipeline::error::HookError;
use crate::automatic_router_pipeline::seams::CompactionArm;
use crate::cache_cost_routing::PreRoutingResponse;
use crate::catalog_updates::catalog::DeploymentCatalog;
use crate::complexity_placement::params_on_request::TierTarget;
use crate::model_catalog_lookup::alias::AliasMap;
use crate::model_catalog_lookup::lookup::CatalogLookup;
use crate::pre_routing_registry::Request;
use crate::router_core::pipeline::pre_routing::PreRoutingHook;
use crate::router_core::pipeline::select::{Selected, apply};
use crate::router_core::services::RouteServices;
use crate::router_predicates::JsonMap;
use crate::routing_groups::index::RoutingGroupIndex;
use crate::strategy_dispatch::strategy::RoutingStrategy;

const USER: &str = r#"[{"role": "user", "content": "write a long essay on rivers"}]"#;

// a pre-routing strategy with a fixed answer, which arms the handle it is lent with the model it picks
struct Scripted {
    reply: Option<PreRoutingResponse>,
    calls: AtomicUsize,
}

impl Scripted {
    fn answering(reply: Option<PreRoutingResponse>) -> Self {
        Self {
            reply,
            calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl PreRoutingHook for Scripted {
    async fn pre_route(
        &self,
        call: HookCall<'_>,
        arm: Option<&dyn CompactionArm>,
    ) -> Result<Option<PreRoutingResponse>, HookError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(handle) = arm {
            let picked_model = self.reply.as_ref().map(|reply| reply.model.as_str());
            handle.arm(picked_model, call.messages).await?;
        }
        Ok(self.reply.clone())
    }
}

// the model each arm call named
#[derive(Default)]
struct Armed(Mutex<Vec<Option<String>>>);

#[async_trait]
impl CompactionArm for Armed {
    async fn arm(
        &self,
        model: Option<&str>,
        _messages: Option<&[Message]>,
    ) -> Result<(), ErrorClass> {
        self.0.lock().unwrap().push(model.map(str::to_owned));
        Ok(())
    }
}

// a router that registered the scripted strategy
struct Hooked(Scripted);

impl RouteServices for Hooked {
    fn pre_routing(&self) -> Option<&dyn PreRoutingHook> {
        Some(&self.0)
    }
}

fn no_provider(_model: &str) -> Option<String> {
    None
}

fn reply(model: &str, litellm_params: Option<JsonMap>) -> Option<PreRoutingResponse> {
    Some(PreRoutingResponse {
        model: model.to_owned(),
        messages: Some(from_str(USER).unwrap()),
        routing_decision: None,
        session_affinity_ttl_seconds: None,
        litellm_params,
    })
}

// the hook over the marker name, then what the selection writes before it resolves the group
async fn pre_route(
    hook: &dyn PreRoutingHook,
    kwargs: &mut JsonMap,
    arm: Option<&dyn CompactionArm>,
) -> Option<Selected> {
    let messages: Vec<Message> = from_str(USER).unwrap();
    let request = Request::default();
    let call = HookCall {
        model: "smart",
        request_kwargs: &mut *kwargs,
        messages: Some(&messages),
        input: None,
        specific_deployment: false,
        request: &request,
    };
    let answer = hook.pre_route(call, arm).await.unwrap();
    let catalog = DeploymentCatalog::default();
    let aliases = AliasMap::new();
    let groups = RoutingGroupIndex::default();
    let lookup = CatalogLookup {
        catalog: &catalog,
        model_group_alias: &aliases,
        routing_groups: &groups,
        inferred_provider: &no_provider,
    };
    let support = Providers::Unknown;
    let target = TierTarget {
        lookup: &lookup,
        support: &support,
    };
    apply(answer, kwargs, &target, false).unwrap()
}

#[tokio::test]
async fn a_replaced_model_routes_in_its_own_group() {
    let hook = Scripted::answering(reply("tier-b", None));
    let mut kwargs = JsonMap::new();
    let selected = pre_route(&hook, &mut kwargs, None).await.unwrap();
    assert_eq!(selected.model, "tier-b");
    assert_eq!(selected.messages, Some(from_str(USER).unwrap()));
    let fixture = Fixture::plain(vec![
        deployment("smart", "marker", &[]),
        deployment("tier-b", "b-1", &[]),
    ]);
    let setup = RequestSetup::new(&selected.model);
    let mut random = seeded();
    let result = run_route(
        &fixture,
        &setup,
        &NoServices,
        RoutingStrategy::SimpleShuffle,
        &mut random,
    )
    .await
    .unwrap();
    assert_eq!(result.group, "tier-b");
    assert_eq!(picked(&result), "b-1");
}

#[tokio::test]
async fn the_tier_params_are_pinned_on_the_request() {
    let params = object(&[("max_tokens", number(64)), ("top_k", number(5))]);
    let hook = Scripted::answering(reply("tier-b", Some(params)));
    let mut kwargs = object(&[("max_tokens", number(1000))]);
    pre_route(&hook, &mut kwargs, None).await.unwrap();
    assert_eq!(kwargs.get("max_tokens"), Some(&number(64)));
    assert_eq!(kwargs.get("top_k"), Some(&number(5)));
    let ceiling = object(&[("max_tokens", number(1000))]);
    let stamped = object(&[("_client_output_ceiling", Json::Object(ceiling))]);
    assert_eq!(kwargs.get("metadata"), Some(&Json::Object(stamped)));
}

#[tokio::test]
async fn the_selection_is_stamped_in_the_metadata_bucket() {
    let hook = Scripted::answering(reply("tier-b", None));
    let mut kwargs = object(&[("litellm_metadata", Json::Object(JsonMap::new()))]);
    pre_route(&hook, &mut kwargs, None).await.unwrap();
    let selected = object(&[("pre_routing_selected_model", text("tier-b"))]);
    assert_eq!(
        kwargs.get("litellm_metadata"),
        Some(&Json::Object(selected))
    );
    assert_eq!(kwargs.get("metadata"), None);
}

#[tokio::test]
async fn no_answer_leaves_the_request_and_the_group_alone() {
    let hook = Scripted::answering(None);
    let metadata = object(&[("tags", Json::List(vec![text("a")]))]);
    let original = object(&[
        ("max_tokens", number(10)),
        ("metadata", Json::Object(metadata)),
    ]);
    let mut kwargs = original.clone();
    assert_eq!(pre_route(&hook, &mut kwargs, None).await, None);
    assert_eq!(kwargs, original);
}

#[tokio::test]
async fn a_pass_without_pins_restores_the_callers_ceiling() {
    let ceiling = object(&[("max_tokens", number(1000))]);
    let metadata = object(&[("_client_output_ceiling", Json::Object(ceiling))]);
    let mut kwargs = object(&[
        ("max_tokens", number(64)),
        ("max_output_tokens", number(64)),
        ("metadata", Json::Object(metadata)),
    ]);
    let hook = Scripted::answering(None);
    assert_eq!(pre_route(&hook, &mut kwargs, None).await, None);
    assert_eq!(kwargs.get("max_tokens"), Some(&number(1000)));
    assert_eq!(kwargs.get("max_output_tokens"), None);
}

#[tokio::test]
async fn the_arm_handed_to_the_selection_reaches_the_hook() {
    let hook = Scripted::answering(reply("tier-b", None));
    let armed = Armed::default();
    let mut kwargs = JsonMap::new();
    pre_route(&hook, &mut kwargs, Some(&armed)).await.unwrap();
    assert_eq!(*armed.0.lock().unwrap(), vec![Some("tier-b".to_owned())]);
}

#[tokio::test]
async fn prepare_and_route_never_call_the_hook() {
    let services = Hooked(Scripted::answering(reply("tier-b", None)));
    let fixture = Fixture::plain(vec![deployment("smart", "marker", &[])]);
    let mut random = seeded();
    let result = run_route(
        &fixture,
        &RequestSetup::new("smart"),
        &services,
        RoutingStrategy::SimpleShuffle,
        &mut random,
    )
    .await
    .unwrap();
    assert_eq!(picked(&result), "marker");
    assert_eq!(services.0.calls.load(Ordering::SeqCst), 0);
}
