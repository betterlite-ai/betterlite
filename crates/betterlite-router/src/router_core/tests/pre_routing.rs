use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_prompts::message_content::Message;
use rstest::rstest;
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
use crate::complexity_placement::error::TierPlacementError;
use crate::complexity_placement::params_on_request::{TierTarget, pin_tier_params_onto_request};
use crate::model_catalog_lookup::alias::AliasMap;
use crate::model_catalog_lookup::lookup::CatalogLookup;
use crate::pre_routing_registry::Request;
use crate::router_core::attempt::AttemptResult;
use crate::router_core::error::RoutingError;
use crate::router_core::pipeline::pre_routing::PreRoutingHook;
use crate::router_core::pipeline::select::{RouteMessages, SelectRoute, select};
use crate::router_core::services::RouteServices;
use crate::router_predicates::JsonMap;
use crate::routing_groups::index::RoutingGroupIndex;
use crate::strategy_dispatch::strategy::RoutingStrategy;

const USER: &str = r#"[{"role": "user", "content": "write a long essay on rivers"}]"#;
const ROUTED: &str = r#"[{"role": "user", "content": "rivers"}]"#;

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

// what the selection handed its route: the model, whether the call's own messages stayed, the hook's messages and the request
#[derive(Debug, PartialEq)]
struct Handed {
    model: String,
    own_messages: bool,
    messages: Option<Vec<Message>>,
    kwargs: JsonMap,
}

// prepare and route over the fixture's groups and the selection's own services, keeping what each call was handed
struct FixtureRoute<'route> {
    fixture: Fixture,
    services: &'route dyn RouteServices,
    handed: Mutex<Vec<Handed>>,
}

fn no_provider(_model: &str) -> Option<String> {
    None
}

#[async_trait]
impl SelectRoute for FixtureRoute<'_> {
    type Routed = AttemptResult;
    type Error = RoutingError;

    // an empty model list accepts every tier param, so the pins land as the strategy handed them
    fn pin(
        &self,
        model: &str,
        tier_params: &JsonMap,
        request_kwargs: &mut JsonMap,
        responses_call: bool,
    ) -> Result<bool, TierPlacementError> {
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
        pin_tier_params_onto_request(&target, model, tier_params, request_kwargs, responses_call)
    }

    async fn route(
        &self,
        model: &str,
        messages: RouteMessages<'_>,
        request_kwargs: &JsonMap,
    ) -> Result<AttemptResult, RoutingError> {
        let (own_messages, replaced) = match messages {
            RouteMessages::Own => (true, None),
            RouteMessages::Replaced(listed) => (false, listed.map(<[Message]>::to_vec)),
        };
        self.handed.lock().unwrap().push(Handed {
            model: model.to_owned(),
            own_messages,
            messages: replaced,
            kwargs: request_kwargs.clone(),
        });
        let setup = RequestSetup::new(model);
        let mut random = seeded();
        let strategy = RoutingStrategy::SimpleShuffle;
        run_route(&self.fixture, &setup, self.services, strategy, &mut random).await
    }
}

fn reply(model: &str, litellm_params: Option<JsonMap>) -> PreRoutingResponse {
    PreRoutingResponse {
        model: model.to_owned(),
        messages: Some(from_str(ROUTED).unwrap()),
        routing_decision: None,
        session_affinity_ttl_seconds: None,
        litellm_params,
    }
}

// the marker name selected through the one selection entry, over the marker's group and the tier-b group
async fn select_smart(
    services: &dyn RouteServices,
    kwargs: &mut JsonMap,
    arm: Option<&dyn CompactionArm>,
) -> (AttemptResult, Vec<Handed>) {
    let messages: Vec<Message> = from_str(USER).unwrap();
    let request = Request::default();
    let call = HookCall {
        model: "smart",
        request_kwargs: kwargs,
        messages: Some(&messages),
        input: None,
        specific_deployment: false,
        request: &request,
    };
    let route = FixtureRoute {
        fixture: Fixture::plain(vec![
            deployment("smart", "marker", &[]),
            deployment("tier-b", "b-1", &[]),
        ]),
        services,
        handed: Mutex::new(Vec::new()),
    };
    let result = select(services, call, arm, &route).await.unwrap();
    (result, route.handed.into_inner().unwrap())
}

#[tokio::test]
async fn a_replaced_model_routes_in_its_own_group() {
    let services = Hooked(Scripted::answering(Some(reply("tier-b", None))));
    let mut kwargs = JsonMap::new();
    let (result, handed) = select_smart(&services, &mut kwargs, None).await;
    assert_eq!(result.group, "tier-b");
    assert_eq!(picked(&result), "b-1");
    let expected = Handed {
        model: "tier-b".to_owned(),
        own_messages: false,
        messages: Some(from_str(ROUTED).unwrap()),
        kwargs,
    };
    assert_eq!(handed, vec![expected]);
    assert_eq!(services.0.calls.load(Ordering::SeqCst), 1);
}

// every strategy hands back the messages it was lent, and the route reads those as the call's own
#[tokio::test]
async fn the_calls_messages_handed_back_route_as_its_own() {
    let mut answer = reply("tier-b", None);
    answer.messages = Some(from_str(USER).unwrap());
    let services = Hooked(Scripted::answering(Some(answer)));
    let mut kwargs = JsonMap::new();
    let (result, handed) = select_smart(&services, &mut kwargs, None).await;
    assert_eq!(picked(&result), "b-1");
    let expected = Handed {
        model: "tier-b".to_owned(),
        own_messages: true,
        messages: None,
        kwargs,
    };
    assert_eq!(handed, vec![expected]);
}

#[tokio::test]
async fn the_tier_params_are_pinned_on_the_request() {
    let params = object(&[("max_tokens", number(64)), ("top_k", number(5))]);
    let services = Hooked(Scripted::answering(Some(reply("tier-b", Some(params)))));
    let mut kwargs = object(&[("max_tokens", number(1000))]);
    let (_, handed) = select_smart(&services, &mut kwargs, None).await;
    assert_eq!(kwargs.get("max_tokens"), Some(&number(64)));
    assert_eq!(kwargs.get("top_k"), Some(&number(5)));
    let ceiling = object(&[("max_tokens", number(1000))]);
    let stamped = object(&[("_client_output_ceiling", Json::Object(ceiling))]);
    assert_eq!(kwargs.get("metadata"), Some(&Json::Object(stamped)));
    assert_eq!(handed[0].kwargs, kwargs);
}

#[tokio::test]
async fn the_selection_is_stamped_in_the_metadata_bucket() {
    let services = Hooked(Scripted::answering(Some(reply("tier-b", None))));
    let mut kwargs = object(&[("litellm_metadata", Json::Object(JsonMap::new()))]);
    let (_, handed) = select_smart(&services, &mut kwargs, None).await;
    let selected = object(&[("pre_routing_selected_model", text("tier-b"))]);
    assert_eq!(
        kwargs.get("litellm_metadata"),
        Some(&Json::Object(selected))
    );
    assert_eq!(kwargs.get("metadata"), None);
    assert_eq!(handed[0].kwargs, kwargs);
}

#[tokio::test]
async fn no_answer_leaves_the_request_and_the_group_alone() {
    let services = Hooked(Scripted::answering(None));
    let metadata = object(&[("tags", Json::List(vec![text("a")]))]);
    let original = object(&[
        ("max_tokens", number(10)),
        ("metadata", Json::Object(metadata)),
    ]);
    let mut kwargs = original.clone();
    let (result, handed) = select_smart(&services, &mut kwargs, None).await;
    assert_eq!(kwargs, original);
    assert_eq!(picked(&result), "marker");
    assert_eq!(handed[0].model, "smart");
    assert!(handed[0].own_messages);
    assert_eq!(services.0.calls.load(Ordering::SeqCst), 1);
}

// _restore_client_ceiling_no_tier_pins runs on every async selection: with no strategy registered and with one that answers nothing
#[rstest]
#[case::no_strategy_registered(false)]
#[case::a_strategy_that_answers_nothing(true)]
#[tokio::test]
async fn a_pass_without_pins_restores_the_callers_ceiling(#[case] registered: bool) {
    let hooked = Hooked(Scripted::answering(None));
    let services: &dyn RouteServices = if registered { &hooked } else { &NoServices };
    let ceiling = object(&[("max_tokens", number(1000))]);
    let metadata = object(&[("_client_output_ceiling", Json::Object(ceiling))]);
    let mut kwargs = object(&[
        ("max_tokens", number(64)),
        ("max_output_tokens", number(64)),
        ("metadata", Json::Object(metadata)),
    ]);
    let (_, handed) = select_smart(services, &mut kwargs, None).await;
    assert_eq!(kwargs.get("max_tokens"), Some(&number(1000)));
    assert_eq!(kwargs.get("max_output_tokens"), None);
    assert_eq!(handed[0].kwargs, kwargs);
}

#[tokio::test]
async fn the_arm_handed_to_the_selection_reaches_the_hook() {
    let services = Hooked(Scripted::answering(Some(reply("tier-b", None))));
    let armed = Armed::default();
    let mut kwargs = JsonMap::new();
    let (result, _) = select_smart(&services, &mut kwargs, Some(&armed)).await;
    assert_eq!(*armed.0.lock().unwrap(), vec![Some("tier-b".to_owned())]);
    assert_eq!(result.group, "tier-b");
}

#[tokio::test]
async fn prepare_and_route_never_call_the_hook() {
    let services = Hooked(Scripted::answering(Some(reply("tier-b", None))));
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
