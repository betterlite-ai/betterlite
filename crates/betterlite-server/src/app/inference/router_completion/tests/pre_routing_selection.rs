use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_models::decisions::Json;
use betterlite_router::automatic_router_pipeline::HookCall;
use betterlite_router::automatic_router_pipeline::error::HookError;
use betterlite_router::automatic_router_pipeline::seams::CompactionArm;
use betterlite_router::cache_cost_routing::PreRoutingResponse;
use betterlite_router::router_core::pipeline::pre_routing::PreRoutingHook;
use betterlite_router_ports::completion_ports::compaction::summary::RouterSummary;
use betterlite_router_ports::completion_ports::routing::RoutingAdapter;
use betterlite_router_ports::router_source::RouterSource;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::router_completion::ports::Routing;
use betterlite_sdk::router_completion::{RouterCompletion, RouterCompletionParts};
use serde_json::{Number, from_str};

use super::compaction::{
    Compacting, assert_compacted, compacting, long_request, router_state, short_request, turns,
};
use super::{Inputs, json_request, model_of, object_fields, proxy_seam, response_body};
use crate::app::inference::router_completion::assemble::parts;
use crate::app::inference::router_completion::settings::router_settings;
use crate::routing::router_core::startup::startup_services;
use crate::state::ServerState;

const TIER: &str = "openai/gpt-4o-mini";

// stands in for B021's service: it records each model it saw, arms the call when told to, and answers or refuses
struct TierHook {
    answer: Option<PreRoutingResponse>,
    arms: bool,
    refuses: bool,
    models: Mutex<Vec<String>>,
}

fn tier_hook(params: Option<&str>, arms: bool) -> Arc<TierHook> {
    Arc::new(TierHook {
        answer: Some(PreRoutingResponse {
            model: String::from("tier-model"),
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

#[async_trait]
impl PreRoutingHook for TierHook {
    async fn pre_route(
        &self,
        call: HookCall<'_>,
        arm: Option<&dyn CompactionArm>,
    ) -> Result<Option<PreRoutingResponse>, HookError> {
        self.models.lock().unwrap().push(call.model.to_owned());
        if self.refuses {
            let details =
                ResponseDetails::for_provider(String::from("the router refused"), None, "litellm");
            return Err(HookError::from(ErrorClass::PermissionDenied(Box::new(
                details,
            ))));
        }
        if self.arms
            && let Some(handle) = arm
        {
            handle.arm(Some(call.model), call.messages).await?;
        }
        Ok(self.answer.clone())
    }
}

// the production selection adapter over services that carry the hook
fn hooked_routing(state: &Arc<ServerState>, hook: &Arc<TierHook>) -> Arc<dyn Routing> {
    let runtime = state.token_limits.as_ref().unwrap();
    let seam = proxy_seam(state).unwrap();
    let inputs = Inputs::load(state, &seam).unwrap();
    let mut config = inputs.routing_config(&state.config, runtime).unwrap();
    let shared: Arc<dyn PreRoutingHook> = Arc::<TierHook>::clone(hook);
    let services = startup_services(state, &state.config, Some(runtime), &seam.cache)
        .unwrap()
        .with_pre_routing(shared);
    config.services = Arc::new(services);
    let router_handle = Arc::clone(&state.shared.router);
    let source: Arc<dyn RouterSource> = router_handle;
    Arc::new(RoutingAdapter {
        source,
        config: Arc::new(config),
    })
}

// the assembled completion with its selection running the hook, and its summary router bound to it
fn hooked_completion(
    state: &Arc<ServerState>,
    target: &Arc<Compacting>,
    hook: &Arc<TierHook>,
) -> RouterCompletion {
    let seam = proxy_seam(state).unwrap();
    let async_target: Arc<dyn CallTarget> = Arc::<Compacting>::clone(target);
    let sync_target: Arc<dyn CallTarget> = Arc::<Compacting>::clone(target);
    let summary = Arc::new(RouterSummary::default());
    let (built, _services) = parts(state, &seam, async_target, sync_target, &summary).unwrap();
    let completion = RouterCompletion {
        parts: Arc::new(RouterCompletionParts {
            routing: hooked_routing(state, hook),
            ..built
        }),
        settings: Arc::new(router_settings(&seam).unwrap()),
        counters: Arc::new(Mutex::new(BTreeMap::new())),
    };
    summary.bind(&completion);
    completion
}

fn selected_model(request: &RequestMap) -> Option<&Json> {
    let Some(Json::Object(metadata)) = request.get("metadata") else {
        panic!("the attempt carries no metadata");
    };
    metadata.get("pre_routing_selected_model")
}

#[tokio::test]
async fn pre_routing_sends_the_call_to_the_tier_with_its_pinned_params() {
    let state = router_state("");
    let target = compacting(0, false);
    let hook = tier_hook(Some(r#"{"max_tokens": 64, "temperature": 0.2}"#), false);
    let completion = hooked_completion(&state, &target, &hook);
    let mut request = short_request("auto-compact");
    request.insert(
        String::from("max_tokens"),
        Json::Number(Number::from(500_u32)),
    );
    // record_pre_routing_selection stamps only a metadata bucket the caller sent
    request.insert(String::from("metadata"), Json::Object(RequestMap::new()));
    let body = response_body(completion.acompletion(request, None, None).await.unwrap());
    assert_eq!(
        object_fields(&body).get("id"),
        Some(&Json::Text(String::from("answer")))
    );
    assert_eq!(
        *hook.models.lock().unwrap(),
        vec![String::from("auto-compact")]
    );
    let seen = target.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(model_of(&seen[0]), TIER);
    assert_eq!(
        seen[0].get("max_tokens"),
        Some(&Json::Number(Number::from(64_u32)))
    );
    assert_eq!(seen[0].get("temperature"), Some(&from_str("0.2").unwrap()));
    assert_eq!(
        selected_model(&seen[0]),
        Some(&Json::Text(String::from("tier-model")))
    );
}

#[tokio::test]
async fn pre_routing_without_an_answer_keeps_the_group_and_restores_the_callers_ceiling() {
    let state = router_state("");
    let target = compacting(0, false);
    let hook = Arc::new(TierHook {
        answer: None,
        arms: false,
        refuses: false,
        models: Mutex::new(Vec::new()),
    });
    let completion = hooked_completion(&state, &target, &hook);
    let request = json_request(
        r#"{"model": "tier-model", "messages": [{"role": "user", "content": "hi"}], "max_tokens": 64, "metadata": {"_client_output_ceiling": {"max_tokens": 500}}}"#,
    );
    response_body(completion.acompletion(request, None, None).await.unwrap());
    assert_eq!(
        *hook.models.lock().unwrap(),
        vec![String::from("tier-model")]
    );
    let seen = target.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(model_of(&seen[0]), TIER);
    assert_eq!(
        seen[0].get("max_tokens"),
        Some(&Json::Number(Number::from(500_u32)))
    );
    assert_eq!(selected_model(&seen[0]), None);
}

#[tokio::test]
async fn pre_routing_arms_once() {
    let state = router_state("  num_retries: 1\n");
    let target = compacting(1, false);
    let hook = tier_hook(None, true);
    let completion = hooked_completion(&state, &target, &hook);
    response_body(
        completion
            .acompletion(long_request("auto-compact"), None, None)
            .await
            .unwrap(),
    );
    // each attempt selects again, so the hook runs twice and the second arm finds the call already compacted
    assert_eq!(
        *hook.models.lock().unwrap(),
        vec![String::from("auto-compact"), String::from("auto-compact")]
    );
    assert_eq!(target.children().len(), 1);
    let parents = target.parents();
    assert_eq!(parents.len(), 2);
    let models: Vec<String> = parents.iter().map(model_of).collect();
    assert_eq!(models, vec![String::from(TIER), String::from(TIER)]);
    assert_compacted(&parents[0]);
    assert_compacted(&parents[1]);
}

#[tokio::test]
async fn pre_routing_skips_the_arming_table_when_the_hook_arms_nothing() {
    let state = router_state("");
    let target = compacting(0, false);
    let hook = tier_hook(None, false);
    let completion = hooked_completion(&state, &target, &hook);
    response_body(
        completion
            .acompletion(long_request("auto-compact"), None, None)
            .await
            .unwrap(),
    );
    assert!(target.children().is_empty());
    let parents = target.parents();
    assert_eq!(parents.len(), 1);
    assert_eq!(turns(&parents[0]), turns(&long_request("auto-compact")));
}

#[tokio::test]
async fn pre_routing_rejection_reaches_the_caller() {
    let state = router_state("");
    let target = compacting(0, false);
    let hook = Arc::new(TierHook {
        answer: None,
        arms: false,
        refuses: true,
        models: Mutex::new(Vec::new()),
    });
    let completion = hooked_completion(&state, &target, &hook);
    let Err(error) = completion
        .acompletion(short_request("auto-compact"), None, None)
        .await
    else {
        panic!("the call answered although the hook refused it");
    };
    assert!(matches!(error.class, ErrorClass::PermissionDenied(_)));
    assert!(!hook.models.lock().unwrap().is_empty());
    assert!(target.seen().is_empty());
}
