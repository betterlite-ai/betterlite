use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_models::decisions::Json;
use betterlite_router::automatic_router_pipeline::HookCall;
use betterlite_router::automatic_router_pipeline::error::HookError;
use betterlite_router::automatic_router_pipeline::seams::CompactionArm;
use betterlite_router::cache_cost_routing::PreRoutingResponse;
use betterlite_router::router_core::pipeline::pre_routing::PreRoutingHook;
use betterlite_router::router_core::services::RouteServices;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::{CallCompaction, Routing as _};
use betterlite_sdk::router_completion::types::{Deployment, RouterError, Selection};
use rstest::rstest;
use serde_json::from_str;

use super::super::applied::install_applied;
use super::super::routed;
use super::super::support::{Services, chat_request, entry, lock, parts, text};
use super::picked_id;
use crate::proxy_router::router::ProxyRouter;

// stands in for B021's service: it records each model it saw, arms the call when told to, and answers or refuses
struct TierHook {
    answer: Option<PreRoutingResponse>,
    // None arms nothing; Some carries the name the hook arms with, as B021 arms with the strategy's registered name
    arms: Option<Option<&'static str>>,
    refuses: bool,
    models: Mutex<Vec<String>>,
}

#[async_trait]
impl PreRoutingHook for TierHook {
    async fn pre_route(
        &self,
        call: HookCall<'_>,
        arm: Option<&dyn CompactionArm>,
    ) -> Result<Option<PreRoutingResponse>, HookError> {
        lock(&self.models).push(call.model.to_owned());
        if self.refuses {
            let details =
                ResponseDetails::for_provider(String::from("the router refused"), None, "litellm");
            return Err(HookError::from(ErrorClass::PermissionDenied(Box::new(
                details,
            ))));
        }
        if let (Some(name), Some(handle)) = (self.arms, arm) {
            handle.arm(name, call.messages).await?;
        }
        Ok(self.answer.clone())
    }
}

// a router whose services register the hook
struct Hooked(Arc<TierHook>);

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

fn tier_hook(params: Option<&str>, arms: Option<Option<&'static str>>) -> Arc<TierHook> {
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
    assert_eq!(*lock(&hook.models), vec![String::from("chat")]);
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

#[tokio::test]
async fn switching_the_live_strategy_changes_whether_the_hook_runs() {
    let router = tiers();
    let hook = tier_hook(None, None);
    let routing = routed(Arc::clone(&router), Hooked(Arc::clone(&hook)));
    let request = chat_request("chat");
    let messages = request.get("messages").unwrap();
    let selection = Selection("chat", messages, None, &request, None, None);

    install_applied(&router, &[("routing_strategy", r#""usage-based-routing""#)]);
    let legacy = routing.select_editing(&selection).await.unwrap();
    assert_eq!(picked_id(&legacy.deployment), Some(&text("dep-marker")));
    assert!(legacy.edits.is_empty() && legacy.removed.is_empty());
    assert!(lock(&hook.models).is_empty());

    install_applied(&router, &[("routing_strategy", r#""simple-shuffle""#)]);
    let native = routing.select_editing(&selection).await.unwrap();
    assert_eq!(picked_id(&native.deployment), Some(&text("dep-tier")));
    assert_eq!(*lock(&hook.models), vec![String::from("chat")]);
}

// the hook arms the call by its own pick, the arming table only arms a router with no hook, and either way once
#[rstest]
#[case::hook_arming_by_the_requested_group(true, Some(None), &["chat"])]
#[case::hook_arming_by_its_router_name(true, Some(Some("router-name")), &["router-name"])]
#[case::silent_hook(true, None, &[])]
#[case::no_hook(false, None, &["chat"])]
#[tokio::test]
async fn the_call_is_armed_once_by_the_hook_or_else_by_the_table(
    #[case] registered: bool,
    #[case] arms: Option<Option<&'static str>>,
    #[case] expected: &[&str],
) {
    let request = chat_request("chat");
    let messages = request.get("messages").cloned().unwrap();
    let hook = registered.then(|| tier_hook(None, arms));
    let routing = match &hook {
        Some(found) => routed(tiers(), Hooked(Arc::clone(found))),
        None => routed(tiers(), Services),
    };
    let handle = Arms::default();
    let selection = Selection("chat", &messages, None, &request, None, Some(&handle));
    let picked = routing.select_editing(&selection).await.unwrap();
    assert_eq!(*lock(&handle.0), expected);
    assert_eq!(picked.removed, Vec::<String>::new());
    let seen = hook.as_ref().map(|found| lock(&found.models).len());
    assert_eq!(seen, registered.then_some(1_usize));
}

#[tokio::test]
async fn a_refusing_hook_answers_its_class_and_picks_nothing() {
    let hook = Arc::new(TierHook {
        answer: None,
        arms: None,
        refuses: true,
        models: Mutex::new(Vec::new()),
    });
    let routing = routed(tiers(), Hooked(Arc::clone(&hook)));
    let request = chat_request("chat");
    let messages = request.get("messages").cloned().unwrap();
    let selection = Selection("chat", &messages, None, &request, None, None);
    let Err(error) = routing.select_editing(&selection).await else {
        panic!("the pick answered although the hook refused it");
    };
    assert!(matches!(error.class, ErrorClass::PermissionDenied(_)));
    assert_eq!(lock(&hook.models).len(), 1);
}
