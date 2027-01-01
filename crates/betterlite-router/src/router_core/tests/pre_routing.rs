use std::collections::BTreeSet;
use std::sync::Mutex;

use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_models::decisions::Json;
use betterlite_prompts::message_content::Message;
use rstest::rstest;
use serde_json::{Number, from_str};

use super::support::{
    Fixture, NoLimits, NoServices, Providers, RequestSetup, deployment, picked, route_context,
    run_route, seeded,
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
use crate::router_core::pipeline::pre_routing::{CallContext, PreRoutingHook};
use crate::router_core::pipeline::select::{
    Hooked, Routed, RoutedMessages, SelectError, SelectionCall, SelectionRoute, select,
};
use crate::router_core::pipeline::{StrategyRoute, prepare, route};
use crate::router_core::services::RouteServices;
use crate::router_predicates::JsonMap;
use crate::routing_groups::index::RoutingGroupIndex;
use crate::strategy::Strategy;
use crate::strategy_dispatch::groups::{
    GroupStrategy, RoutingGroupRoute, RoutingGroups, RoutingScope,
};
use crate::strategy_dispatch::service::StrategyDispatch;
use crate::strategy_dispatch::strategy::RoutingStrategy;
use crate::strategy_dispatch::types::StrategyOverride;

const USER_TURN: &str = r#"[{"role": "user", "content": "write a long essay on rivers"}]"#;
const TIER_TURN: &str = r#"[{"role": "user", "content": "rivers"}]"#;

// answers one fixed response, or refuses, and records the model each call saw and whether an arm came with it
struct FakeHook {
    answer: Option<PreRoutingResponse>,
    refused: bool,
    calls: Mutex<Vec<(String, bool)>>,
}

fn hook(answer: Option<PreRoutingResponse>) -> FakeHook {
    FakeHook {
        answer,
        refused: false,
        calls: Mutex::new(Vec::new()),
    }
}

#[async_trait]
impl PreRoutingHook for FakeHook {
    async fn pre_route(
        &self,
        call: HookCall<'_>,
        arm: Option<&dyn CompactionArm>,
        _context: CallContext<'_>,
    ) -> Result<Option<PreRoutingResponse>, HookError> {
        self.calls
            .lock()
            .unwrap()
            .push((call.model.to_owned(), arm.is_some()));
        if let Some(handle) = arm {
            handle.arm(Some(call.model), call.messages).await?;
        }
        if self.refused {
            let details = ResponseDetails::for_provider(String::from("refused"), None, "litellm");
            return Err(HookError::from(ErrorClass::PermissionDenied(Box::new(
                details,
            ))));
        }
        Ok(self.answer.clone())
    }
}

// the group each arm call named
#[derive(Default)]
struct RecordingArm {
    groups: Mutex<Vec<Option<String>>>,
}

#[async_trait]
impl CompactionArm for RecordingArm {
    async fn arm(
        &self,
        model: Option<&str>,
        _messages: Option<&[Message]>,
    ) -> Result<(), ErrorClass> {
        self.groups.lock().unwrap().push(model.map(str::to_owned));
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
enum Failure {
    #[error(transparent)]
    Route(#[from] RoutingError),
    #[error(transparent)]
    Pin(#[from] TierPlacementError),
}

#[derive(Debug, PartialEq, Eq)]
enum SeenMessages {
    Caller,
    Hooked(Option<Vec<Message>>),
}

// a router over "smart" and "tier", whose routing group sends "tier" least-busy while the router shuffles
struct FixtureRoute {
    fixture: Fixture,
    groups: RoutingGroups,
    seen: Mutex<Vec<(String, SeenMessages)>>,
}

fn router() -> FixtureRoute {
    let groups = RoutingGroups::new(vec![RoutingGroupRoute {
        name: String::from("tiers"),
        models: vec![String::from("tier")],
        strategy: GroupStrategy::Routing(RoutingStrategy::LeastBusy),
        selector: None,
    }])
    .unwrap();
    FixtureRoute {
        fixture: Fixture::plain(vec![
            deployment("smart", "marker", &[]),
            deployment("tier", "small", &[]),
            deployment("tier", "large", &[]),
        ]),
        groups,
        seen: Mutex::new(Vec::new()),
    }
}

#[async_trait]
impl SelectionRoute for FixtureRoute {
    type Answer = AttemptResult;
    type Error = Failure;

    fn pin(
        &self,
        model: &str,
        tier_params: &JsonMap,
        request_kwargs: &mut JsonMap,
        responses_call: bool,
    ) -> Result<bool, Failure> {
        let catalog = DeploymentCatalog::default();
        let aliases = AliasMap::new();
        let groups = RoutingGroupIndex::default();
        let no_provider = |_: &str| None::<String>;
        let lookup = CatalogLookup {
            catalog: &catalog,
            model_group_alias: &aliases,
            routing_groups: &groups,
            inferred_provider: &no_provider,
        };
        let target = TierTarget {
            lookup: &lookup,
            support: &Providers::Unknown,
        };
        Ok(pin_tier_params_onto_request(
            &target,
            model,
            tier_params,
            request_kwargs,
            responses_call,
        )?)
    }

    async fn route(&self, routed: Routed<'_>) -> Result<AttemptResult, Failure> {
        let messages = match routed.messages {
            RoutedMessages::Caller => SeenMessages::Caller,
            RoutedMessages::Hooked(rows) => SeenMessages::Hooked(rows.map(<[Message]>::to_vec)),
        };
        self.seen
            .lock()
            .unwrap()
            .push((routed.model.to_owned(), messages));
        let setup = RequestSetup::new(routed.model);
        let request = setup.request();
        let (limits, params) = (NoLimits, Providers::Unknown);
        let context = route_context(&request, &NoServices, &limits, &params);
        let shadowing = BTreeSet::new();
        let mut dispatch = StrategyDispatch::new(RoutingStrategy::SimpleShuffle, None).unwrap();
        let mut routing = StrategyRoute {
            dispatch: &mut dispatch,
            override_strategy: StrategyOverride::Absent,
            scope: RoutingScope {
                groups: &self.groups,
                shadowing: &shadowing,
            },
        };
        let resolved = {
            let resolver = self.fixture.resolver();
            prepare(&resolver, &context, &mut routing)?
        };
        let mut random = seeded();
        Ok(route(&context, routing.dispatch, resolved, &mut random).await?)
    }
}

fn answer(model: &str, messages: Option<&str>, params: Option<&str>) -> PreRoutingResponse {
    PreRoutingResponse {
        model: model.to_owned(),
        messages: messages.map(|text| from_str(text).unwrap()),
        routing_decision: None,
        session_affinity_ttl_seconds: None,
        litellm_params: params.map(|text| from_str(text).unwrap()),
    }
}

// one async selection of "smart" over the router, with the caller's turn or the responses input
async fn run(
    hooked: Hooked<'_>,
    request_kwargs: &mut JsonMap,
    route: &FixtureRoute,
    input: Option<&Json>,
) -> Result<AttemptResult, SelectError<Failure>> {
    let turn: Vec<Message> = from_str(USER_TURN).unwrap();
    let request = Request::default();
    let call = SelectionCall {
        model: "smart",
        messages: input.is_none().then_some(turn.as_slice()),
        input,
        specific_deployment: false,
        request: &request,
    };
    select(hooked, call, request_kwargs, route).await
}

fn hooked_by(hook: &FakeHook) -> Hooked<'_> {
    Hooked {
        hook: Some(hook),
        arm: None,
        context: CallContext::default(),
    }
}

#[tokio::test]
async fn replaced_model_resolves_its_own_group_and_strategy() {
    let fake = hook(Some(answer("tier", Some(TIER_TURN), None)));
    let router = router();
    let mut request = from_str::<JsonMap>(r#"{"metadata": {}}"#).unwrap();
    let result = run(hooked_by(&fake), &mut request, &router, None)
        .await
        .unwrap();
    assert_eq!(result.group, "tier");
    assert_eq!(picked(&result), "small");
    assert_eq!(result.strategy, Some(Strategy::LeastBusy));
    assert_eq!(
        *fake.calls.lock().unwrap(),
        vec![(String::from("smart"), false)]
    );
    let replaced = SeenMessages::Hooked(Some(from_str(TIER_TURN).unwrap()));
    assert_eq!(
        *router.seen.lock().unwrap(),
        vec![(String::from("tier"), replaced)]
    );
    assert_eq!(
        request,
        from_str::<JsonMap>(r#"{"metadata": {"pre_routing_selected_model": "tier"}}"#).unwrap()
    );
}

#[tokio::test]
async fn no_answer_keeps_the_group_and_the_router_strategy() {
    let fake = hook(None);
    let router = router();
    let mut request = from_str::<JsonMap>(r#"{"metadata": {"tags": ["a"]}}"#).unwrap();
    let before = request.clone();
    let result = run(hooked_by(&fake), &mut request, &router, None)
        .await
        .unwrap();
    assert_eq!(result.group, "smart");
    assert_eq!(result.strategy, Some(Strategy::SimpleShuffle));
    assert_eq!(fake.calls.lock().unwrap().len(), 1);
    assert_eq!(
        *router.seen.lock().unwrap(),
        vec![(String::from("smart"), SeenMessages::Caller)]
    );
    assert_eq!(request, before);
}

#[tokio::test]
async fn no_hook_leaves_the_request_and_the_group_alone() {
    let router = router();
    let mut request = from_str::<JsonMap>(r#"{"metadata": {}, "max_tokens": 10}"#).unwrap();
    let before = request.clone();
    let unhooked = Hooked {
        hook: None,
        arm: None,
        context: CallContext::default(),
    };
    let result = run(unhooked, &mut request, &router, None).await.unwrap();
    assert_eq!(result.group, "smart");
    assert_eq!(picked(&result), "marker");
    assert_eq!(request, before);
}

#[tokio::test]
async fn an_answer_without_messages_hands_the_route_none() {
    let fake = hook(Some(answer("tier", None, None)));
    let router = router();
    let mut request = JsonMap::new();
    run(hooked_by(&fake), &mut request, &router, None)
        .await
        .unwrap();
    assert_eq!(
        *router.seen.lock().unwrap(),
        vec![(String::from("tier"), SeenMessages::Hooked(None))]
    );
}

#[tokio::test]
async fn tier_params_are_pinned_on_the_request() {
    let params = r#"{"max_tokens": 64, "temperature": 0.2}"#;
    let fake = hook(Some(answer("tier", None, Some(params))));
    let router = router();
    let mut request =
        from_str::<JsonMap>(r#"{"metadata": {}, "max_completion_tokens": 900}"#).unwrap();
    run(hooked_by(&fake), &mut request, &router, None)
        .await
        .unwrap();
    let expected = r#"{"metadata": {"pre_routing_selected_model": "tier", "_client_output_ceiling": {"max_completion_tokens": 900}}, "max_tokens": 64, "temperature": 0.2}"#;
    assert_eq!(request, from_str::<JsonMap>(expected).unwrap());
}

#[tokio::test]
async fn a_responses_call_pins_the_ceiling_as_max_output_tokens() {
    let fake = hook(Some(answer("tier", None, Some(r#"{"max_tokens": 64}"#))));
    let router = router();
    let mut request = JsonMap::new();
    let input = Json::Text(String::from("rivers"));
    run(hooked_by(&fake), &mut request, &router, Some(&input))
        .await
        .unwrap();
    assert_eq!(
        request,
        from_str::<JsonMap>(
            r#"{"metadata": {"_client_output_ceiling": {}}, "max_output_tokens": 64}"#
        )
        .unwrap()
    );
}

// a pass that pins no ceiling hands back the caller's own, whether the hook answered nothing, no params or no ceiling
#[rstest]
#[case::no_answer(None)]
#[case::no_params(Some(answer("tier", None, None)))]
#[case::no_ceiling(Some(answer("tier", None, Some(r#"{"temperature": 0.2}"#))))]
#[tokio::test]
async fn no_pinned_ceiling_restores_the_callers(#[case] answered: Option<PreRoutingResponse>) {
    let fake = hook(answered);
    let router = router();
    let mut request = from_str::<JsonMap>(
        r#"{"metadata": {"_client_output_ceiling": {"max_tokens": 500}}, "max_tokens": 64}"#,
    )
    .unwrap();
    run(hooked_by(&fake), &mut request, &router, None)
        .await
        .unwrap();
    assert_eq!(
        request.get("max_tokens"),
        Some(&Json::Number(Number::from(500_u32)))
    );
}

#[tokio::test]
async fn the_restore_runs_without_a_hook() {
    let router = router();
    let mut request = from_str::<JsonMap>(
        r#"{"metadata": {"_client_output_ceiling": {"max_tokens": 500}}, "max_tokens": 64}"#,
    )
    .unwrap();
    let unhooked = Hooked {
        hook: None,
        arm: None,
        context: CallContext::default(),
    };
    run(unhooked, &mut request, &router, None).await.unwrap();
    assert_eq!(
        request.get("max_tokens"),
        Some(&Json::Number(Number::from(500_u32)))
    );
}

#[tokio::test]
async fn the_arm_handed_to_select_reaches_the_hook() {
    let fake = hook(Some(answer("tier", None, None)));
    let arm = RecordingArm::default();
    let router = router();
    let mut request = JsonMap::new();
    let hooked = Hooked {
        hook: Some(&fake),
        arm: Some(&arm),
        context: CallContext::default(),
    };
    run(hooked, &mut request, &router, None).await.unwrap();
    assert_eq!(
        *fake.calls.lock().unwrap(),
        vec![(String::from("smart"), true)]
    );
    assert_eq!(
        *arm.groups.lock().unwrap(),
        vec![Some(String::from("smart"))]
    );
}

#[tokio::test]
async fn a_refusing_hook_stops_the_selection() {
    let mut fake = hook(Some(answer("tier", None, None)));
    fake.refused = true;
    let router = router();
    let mut request = JsonMap::new();
    let error = run(hooked_by(&fake), &mut request, &router, None)
        .await
        .unwrap_err();
    assert!(matches!(error, SelectError::Hook(HookError::Raised { .. })));
    assert!(router.seen.lock().unwrap().is_empty());
}

// the router whose hook would replace every model, which the sync facade's prepare and route never ask for
struct WithHook(FakeHook);

impl RouteServices for WithHook {
    fn pre_routing(&self) -> Option<&dyn PreRoutingHook> {
        Some(&self.0)
    }
}

#[tokio::test]
async fn the_sync_facade_never_calls_the_hook() {
    let services = WithHook(hook(Some(answer("tier", None, None))));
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
    assert_eq!(result.group, "smart");
    assert!(services.0.calls.lock().unwrap().is_empty());
    assert!(services.pre_routing().is_some());
}
