use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_models::decisions::Json;
use betterlite_router::automatic_router_pipeline::error::HookError;
use betterlite_router::automatic_router_pipeline::seams::CompactionArm;
use betterlite_router::automatic_router_pipeline::{FORWARDED_PARAMS_KEY, HookCall};
use betterlite_router::cache_cost_routing::PreRoutingResponse;
use betterlite_router::router_core::pipeline::pre_routing::{CallContext, PreRoutingHook};
use betterlite_router::router_core::services::RouteServices;
use betterlite_router::router_observations::logged::model_info_id;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_sdk::router_completion::ports::{CallCompaction, Routing as _};
use betterlite_sdk::router_completion::types::{AttemptScope, Deployment, RouterError, Selection};
use betterlite_sdk::router_single_calls::{AsyncCall, RouterSingleCalls};
use indexmap::map::Entry;
use rstest::rstest;
use serde_json::from_str;

use super::super::routed;
use super::super::support::{
    Services, chat_request, completion, entry, fallbacks_adapter, lock, parts, server_error, text,
};
use crate::call_ports::fallbacks::BlockingFallbacksAdapter;
use crate::call_ports::pre_call::PreCallChecksAdapter;
use crate::completion_ports::prompts::UnmanagedPrompts;
use crate::completion_ports::tests::applied::install_applied;
use crate::proxy_router::router::ProxyRouter;

pub(crate) enum ArmTarget {
    Requested,
    Registered(&'static str),
}

// Record the model and compaction handle that B021's service receives.
pub(crate) struct TierHook {
    answer: Option<PreRoutingResponse>,
    arms: Option<ArmTarget>,
    refuses: bool,
    pub(crate) marker_timeout: Option<Json>,
    pub(crate) models: Mutex<Vec<(String, bool)>>,
}

#[async_trait]
impl PreRoutingHook for TierHook {
    async fn pre_route(
        &self,
        call: HookCall<'_>,
        arm: Option<&dyn CompactionArm>,
        context: CallContext<'_>,
    ) -> Result<Option<PreRoutingResponse>, HookError> {
        lock(&self.models).push((call.model.to_owned(), context.compaction.is_some()));
        // the hook routes only the marker, as B021 leaves a plain group it has no strategy for unrouted
        if call.model != "chat" {
            return Ok(None);
        }
        if self.refuses {
            let details =
                ResponseDetails::for_provider(String::from("the router refused"), None, "litellm");
            return Err(HookError::from(ErrorClass::PermissionDenied(Box::new(
                details,
            ))));
        }
        if let (Some(target), Some(handle)) = (&self.arms, arm) {
            let name = match target {
                ArmTarget::Requested => None,
                ArmTarget::Registered(group) => Some(*group),
            };
            handle.arm(name, call.messages).await?;
        }
        if let Some(timeout) = &self.marker_timeout
            && let Entry::Vacant(slot) = call.request_kwargs.entry(String::from("timeout"))
        {
            slot.insert(timeout.clone());
            call.request_kwargs.insert(
                String::from(FORWARDED_PARAMS_KEY),
                Json::List(vec![text("timeout")]),
            );
        }
        Ok(self.answer.clone())
    }
}

// a router whose services register the hook
pub(crate) struct Hooked(pub(crate) Arc<TierHook>);

impl RouteServices for Hooked {
    fn pre_routing(&self) -> Option<&dyn PreRoutingHook> {
        Some(self.0.as_ref())
    }
}

// the call's compaction handle, which records the group each arm named
#[derive(Default)]
struct Arms(Mutex<Vec<String>>);

#[async_trait]
impl CallCompaction for Arms {
    async fn arm(
        &self,
        group: &str,
        _request: &RequestMap,
        _messages: &Json,
        _caller: Option<&UserAPIKeyAuth>,
    ) -> Result<(), RouterError> {
        lock(&self.0).push(group.to_owned());
        Ok(())
    }

    fn pending(&self, _request: &RequestMap) -> bool {
        false
    }

    async fn compact(
        &self,
        _deployment: &Deployment,
        request: RequestMap,
    ) -> Result<RequestMap, RouterError> {
        Ok(request)
    }
}

pub(crate) fn tier_hook(params: Option<&str>, arms: Option<ArmTarget>) -> Arc<TierHook> {
    Arc::new(TierHook {
        answer: Some(PreRoutingResponse {
            model: String::from("tier"),
            messages: None,
            routing_decision: None,
            session_affinity_ttl_seconds: None,
            litellm_params: params.map(|text| from_str(text).unwrap()),
        }),
        arms,
        refuses: false,
        marker_timeout: None,
        models: Mutex::new(Vec::new()),
    })
}

// a marker group and the tier group the hook sends it to
fn tiers() -> Arc<ProxyRouter> {
    let entries = vec![
        entry("chat", "dep-marker", "openai/gpt-4o"),
        entry("tier", "dep-tier", "openai/gpt-4o-mini"),
    ];
    Arc::new(ProxyRouter::build(parts(entries)).unwrap())
}

#[tokio::test]
async fn the_hooked_pick_routes_the_replaced_group_and_hands_back_its_writes() {
    let hook = tier_hook(Some(r#"{"max_tokens": 64}"#), None);
    let routing = routed(tiers(), Hooked(Arc::clone(&hook)));
    let mut request = chat_request("chat");
    request.insert(
        String::from("max_completion_tokens"),
        from_str("900").unwrap(),
    );
    request.insert(String::from("metadata"), from_str("{}").unwrap());
    let messages = request.get("messages").cloned().unwrap();
    let selection = Selection("chat", &messages, None, &request, None, None);
    let picked = routing.select_editing(&selection).await.unwrap();
    assert_eq!(*lock(&hook.models), vec![(String::from("chat"), false)]);
    assert_eq!(
        picked.deployment.model_info.get("id"),
        Some(&text("dep-tier"))
    );
    assert_eq!(picked.removed, vec![String::from("max_completion_tokens")]);
    let edits: RequestMap = from_str(
        r#"{"metadata": {"pre_routing_selected_model": "tier", "_client_output_ceiling": {"max_completion_tokens": 900}}, "max_tokens": 64}"#,
    )
    .unwrap();
    assert_eq!(picked.edits, edits);
    let mut sent = request.clone();
    let mut sent_messages = messages.clone();
    picked.apply(&mut sent, &mut sent_messages);
    assert_eq!(sent.get("max_completion_tokens"), None);
    assert_eq!(sent.get("max_tokens"), Some(&from_str("64").unwrap()));
    assert_eq!(sent_messages, messages);
    assert_eq!(request.get("max_tokens"), None);
}

#[tokio::test]
async fn the_sync_pick_never_runs_the_hook() {
    let hook = tier_hook(None, None);
    let routing = routed(tiers(), Hooked(Arc::clone(&hook)));
    let request = chat_request("chat");
    let messages = request.get("messages").cloned().unwrap();
    let selection = Selection("chat", &messages, None, &request, None, None);
    let deployment = routing.select_sync(&selection).await.unwrap();
    assert_eq!(deployment.model_info.get("id"), Some(&text("dep-marker")));
    assert!(lock(&hook.models).is_empty());
}

// A missing group fails in the catalog. Only a native async selector runs the hook before that lookup.
#[rstest]
#[case::usage(RoutingStrategy::UsageBasedRouting, false)]
#[case::budget(RoutingStrategy::ProviderBudgetRouting, false)]
#[case::lar1(RoutingStrategy::Lar1, false)]
#[case::shuffle(RoutingStrategy::SimpleShuffle, true)]
#[case::usage_v2(RoutingStrategy::UsageBasedRoutingV2, true)]
#[case::cost(RoutingStrategy::CostBasedRouting, true)]
#[case::latency(RoutingStrategy::LatencyBasedRouting, true)]
#[case::least_busy(RoutingStrategy::LeastBusy, true)]
#[tokio::test]
async fn only_async_selectors_run_the_hook_before_lookup(
    #[case] strategy: RoutingStrategy,
    #[case] runs_hook: bool,
) {
    let hook = tier_hook(None, None);
    let mut routing = routed(tiers(), Hooked(Arc::clone(&hook)));
    Arc::get_mut(&mut routing.config).unwrap().strategy = strategy;
    let request = chat_request("missing");
    let handle = Arms::default();
    let selection = Selection(
        "missing",
        &request["messages"],
        None,
        &request,
        None,
        Some(&handle),
    );
    routing.select(&selection).await.unwrap_err();
    if runs_hook {
        assert_eq!(*lock(&hook.models), [(String::from("missing"), true)]);
        assert!(lock(&handle.0).is_empty());
    } else {
        assert!(lock(&hook.models).is_empty());
        assert_eq!(*lock(&handle.0), ["missing"]);
    }
}

// the hook arms the call by its own pick, the arming table only arms a router with no hook, and either way once
#[rstest]
#[case::hook_arming_by_the_requested_group(true, Some(ArmTarget::Requested), &["chat"])]
#[case::hook_arming_by_its_router_name(true, Some(ArmTarget::Registered("router-name")), &["router-name"])]
#[case::silent_hook(true, None, &[])]
#[case::no_hook(false, None, &["chat"])]
#[tokio::test]
async fn the_call_is_armed_once_by_the_hook_or_else_by_the_table(
    #[case] registered: bool,
    #[case] arms: Option<ArmTarget>,
    #[case] expected: &[&str],
) {
    let request = chat_request("chat");
    let messages = request.get("messages").cloned().unwrap();
    let hook = registered.then(|| tier_hook(None, arms));
    let routing = hook.as_ref().map_or_else(
        || routed(tiers(), Services),
        |found| routed(tiers(), Hooked(Arc::clone(found))),
    );
    let handle = Arms::default();
    let selection = Selection("chat", &messages, None, &request, None, Some(&handle));
    let picked = routing.select_editing(&selection).await.unwrap();
    assert_eq!(*lock(&handle.0), expected);
    assert_eq!(picked.removed, Vec::<String>::new());
    let seen = hook.as_ref().map(|found| lock(&found.models).clone());
    assert_eq!(seen, registered.then(|| vec![(String::from("chat"), true)]));
}

// LiteLLM's attempt shares the metadata dict the hook stamped, so a route that fails afterwards still names the pick
#[rstest]
#[case::stamped(true, Some("tier"))]
#[case::no_metadata_bucket(false, None)]
#[tokio::test]
async fn a_failed_route_after_the_hook_carries_its_pick(
    #[case] bucket: bool,
    #[case] expected: Option<&str>,
) {
    let lone = vec![entry("chat", "dep-marker", "openai/gpt-4o")];
    let router = Arc::new(ProxyRouter::build(parts(lone)).unwrap());
    let routing = routed(router, Hooked(tier_hook(None, None)));
    let mut request = chat_request("chat");
    if bucket {
        request.insert(String::from("metadata"), from_str("{}").unwrap());
    }
    let messages = request.get("messages").cloned().unwrap();
    let selection = Selection("chat", &messages, None, &request, None, None);
    let Err(failure) = routing.select_for_retry(&selection).await else {
        panic!("the pick found a tier group the router lacks");
    };
    assert_eq!(failure.pre_routing.selection.as_deref(), expected);
    assert_eq!(failure.retry_skip_deployment_id, None);
}

#[tokio::test]
async fn a_refusing_hook_answers_its_class_and_picks_nothing() {
    let hook = Arc::new(TierHook {
        answer: None,
        arms: None,
        refuses: true,
        marker_timeout: None,
        models: Mutex::new(Vec::new()),
    });
    let routing = routed(tiers(), Hooked(Arc::clone(&hook)));
    let request = chat_request("chat");
    let messages = request.get("messages").cloned().unwrap();
    let selection = Selection("chat", &messages, None, &request, None, None);
    let Err(failure) = routing.select_for_retry(&selection).await else {
        panic!("the pick answered although the hook refused it");
    };
    assert!(matches!(
        failure.error.class,
        ErrorClass::PermissionDenied(_)
    ));
    assert_eq!(failure.pre_routing.selection, None);
    assert_eq!(lock(&hook.models).len(), 1);
}

// a text completion executor that fails on the tier and answers on any other deployment, recording each id it was handed
#[derive(Default)]
struct TierFails(Mutex<Vec<String>>);

#[async_trait]
impl GenericCallExecutor for TierFails {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let id = model_info_id(&request.args).unwrap().to_owned();
        lock(&self.0).push(id.clone());
        if id == "dep-tier" {
            return Err(GenericError::from(server_error()));
        }
        Ok(GenericOutcome::Json(
            from_str(r#"{"id": "text-answer"}"#).unwrap(),
        ))
    }
}

fn text_calls(hook: Arc<TierHook>, executor: Arc<dyn GenericCallExecutor>) -> RouterSingleCalls {
    let entries = vec![
        entry("chat", "dep-marker", "openai/gpt-4o"),
        entry("tier", "dep-tier", "openai/gpt-4o-mini"),
        entry("backup", "dep-backup", "openai/gpt-4.1"),
    ];
    let router = Arc::new(ProxyRouter::build(parts(entries)).unwrap());
    install_applied(&router, &[("fallbacks", r#"[{"tier": ["backup"]}]"#)]);
    let mut walk = fallbacks_adapter(Arc::clone(&router));
    Arc::get_mut(&mut walk.config).unwrap().num_retries = 0;
    let blocking = BlockingFallbacksAdapter {
        source: Arc::clone(&walk.source),
        config: Arc::clone(&walk.config),
    };
    let checks = PreCallChecksAdapter {
        source: Arc::clone(&walk.source),
        config: Arc::default(),
    };
    let mut gateway = completion(
        Arc::clone(&router),
        Arc::default(),
        Arc::new(walk),
        Arc::new(UnmanagedPrompts),
    );
    Arc::get_mut(&mut gateway.parts).unwrap().routing = Arc::new(routed(router, Hooked(hook)));
    let executors = vec![(String::from("atext_completion"), executor)];
    RouterSingleCalls::new(gateway, Arc::new(blocking), Arc::new(checks), executors).unwrap()
}

// Router.atext_completion hands the walk the tier its hook picked, so the tier's chain runs.
#[tokio::test]
async fn a_text_completion_falls_back_along_the_failed_tiers_chain() {
    let hook = tier_hook(None, None);
    let executor = Arc::new(TierFails::default());
    let calls = text_calls(Arc::clone(&hook), Arc::<TierFails>::clone(&executor));
    let request: RequestMap = from_str(r#"{"metadata": {}}"#).unwrap();
    let call = AsyncCall::TextCompletion("hello");
    let scope = AttemptScope::default();
    calls
        .async_call("chat", call, request, &scope)
        .await
        .unwrap();
    assert_eq!(
        *lock(&executor.0),
        vec![String::from("dep-tier"), String::from("dep-backup")]
    );
    let models: Vec<String> = lock(&hook.models)
        .iter()
        .map(|(model, _)| model.clone())
        .collect();
    assert_eq!(models, vec![String::from("chat"), String::from("backup")]);
}
