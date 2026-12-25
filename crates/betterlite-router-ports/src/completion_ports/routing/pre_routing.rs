use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_prompts::arguments::json::Object;
use betterlite_prompts::message_content::Message;
use betterlite_router::automatic_router_pipeline::HookCall;
use betterlite_router::automatic_router_pipeline::error::HookError;
use betterlite_router::automatic_router_pipeline::seams::CompactionArm;
use betterlite_router::cache_cost_routing::PreRoutingResponse;
use betterlite_router::compaction_executor::is_native_compaction_call;
use betterlite_router::complexity_placement::params_on_request::TierTarget;
use betterlite_router::deployment_catalog::types::Authority;
use betterlite_router::pre_routing_registry::Request;
use betterlite_router::responses_affinity::history::typed_messages;
use betterlite_router::router_core::error::RoutingError;
use betterlite_router::router_core::pipeline::pre_routing::PreRoutingHook;
use betterlite_router::router_core::pipeline::select::{Selected, apply};
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router::tag_routing::request::tags_from_request_kwargs;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::{Deployment, Picked, RouterError, Selection};

use super::RoutingAdapter;
use crate::completion_ports::affinity_parts::AffinityParts;
use crate::completion_ports::error_classes::selection_error;
use crate::completion_ports::reasoning::DynSupport;
use crate::proxy_router::router::ProxyRouter;

// async_get_available_deployment runs the hook only for the strategies with an async pick; the others take the sync facade, which runs none
const HOOKED_STRATEGIES: [RoutingStrategy; 5] = [
    RoutingStrategy::SimpleShuffle,
    RoutingStrategy::UsageBasedRoutingV2,
    RoutingStrategy::CostBasedRouting,
    RoutingStrategy::LatencyBasedRouting,
    RoutingStrategy::LeastBusy,
];

// B021's CompactionArm over the call's handle: B10553's table arms the name the strategy registered, or the requested group when none was selected
struct SelectionArm<'arm, 'request>(&'arm Selection<'request>);

#[async_trait]
impl CompactionArm for SelectionArm<'_, '_> {
    // the hook hands back the call's own messages, which the selection already carries as the JSON the handle reads
    async fn arm(
        &self,
        model: Option<&str>,
        _messages: Option<&[Message]>,
    ) -> Result<(), ErrorClass> {
        let selection = self.0;
        let Some(handle) = selection.5 else {
            return Ok(());
        };
        let group = model.unwrap_or(selection.0);
        handle
            .arm(group, selection.3, selection.1, selection.4)
            .await
            .map_err(|error| error.class)
    }
}

// B10553's arming table by the requested group, for a selection no pre-routing hook arms
pub(super) async fn arm_by_table(selection: &Selection<'_>) -> Result<(), RouterError> {
    if let Some(handle) = selection.5 {
        handle
            .arm(selection.0, selection.3, selection.1, selection.4)
            .await?;
    }
    Ok(())
}

// The pick over the request the selection lends, with the keys the encrypted content affinity check rewrote on it
async fn pick_editing(
    adapter: &RoutingAdapter,
    selection: &Selection<'_>,
) -> Result<(Deployment, RequestMap), RouterError> {
    let services = adapter.config.services.as_ref();
    let parts = AffinityParts::lend(services, selection.3, selection.1);
    let deployment = adapter
        .pick(selection, parts.as_ref().map(|held| &held.lent))
        .await?;
    let edits = parts.map_or_else(|| Ok(RequestMap::new()), AffinityParts::edits)?;
    Ok((deployment, edits))
}

// Router.async_get_available_deployment: the pre-routing hook picks the model the selection resolves, and what it wrote on its copy of the request comes back as edits
pub(super) async fn select_editing(
    adapter: &RoutingAdapter,
    selection: &Selection<'_>,
) -> Result<Picked, RouterError> {
    // the source reconciles the optional checks with the applied list first, so the lend reads the check a fresh update_settings set
    let router = adapter.source.current()?;
    let hooked = HOOKED_STRATEGIES.contains(&adapter.config.strategy);
    let Some(hook) = adapter.config.services.pre_routing().filter(|_| hooked) else {
        arm_by_table(selection).await?;
        let (deployment, edits) = pick_editing(adapter, selection).await?;
        return Ok(Picked {
            deployment,
            edits,
            removed: Vec::new(),
        });
    };
    let mut request = selection.3.clone();
    let messages = typed_messages(Some(selection.1));
    let input = selection
        .3
        .get("input")
        .filter(|value| **value != Json::Null);
    let answer = run_hook(hook, selection, messages.as_deref(), input, &mut request).await?;
    // a call that carries its prompt as input and no messages pins its ceiling as max_output_tokens
    let responses_call = input.is_some() && messages.is_none();
    let selected = settle(adapter, &router, answer, &mut request, responses_call)?;
    let (deployment, filtered) =
        pick_routed(adapter, selection, selected.as_ref(), &request).await?;
    let (mut edits, removed) = request_writes(selection.3, &request);
    edits.extend(filtered);
    Ok(Picked {
        deployment,
        edits,
        removed,
    })
}

// The selection the hook's model and messages make, picked over the request it wrote
async fn pick_routed(
    adapter: &RoutingAdapter,
    selection: &Selection<'_>,
    selected: Option<&Selected>,
    request: &RequestMap,
) -> Result<(Deployment, RequestMap), RouterError> {
    let replaced = selected
        .map(|chosen| message_json(chosen.messages.as_deref()))
        .transpose()?;
    let model = selected.map_or(selection.0, |chosen| chosen.model.as_str());
    let routed = Selection(
        model,
        replaced.as_ref().unwrap_or(selection.1),
        selection.2,
        request,
        selection.4,
        selection.5,
    );
    pick_editing(adapter, &routed).await
}

// the keys the hook set or changed on its copy of the request, and the ones it popped
fn request_writes(before: &RequestMap, after: &RequestMap) -> (RequestMap, Vec<String>) {
    let edits = after
        .iter()
        .filter(|(key, value)| before.get(*key) != Some(*value))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let removed = before
        .keys()
        .filter(|key| !after.contains_key(*key))
        .cloned()
        .collect();
    (edits, removed)
}

// Router.async_pre_routing_hook over the selection's own copy of the request, which LiteLLM's hook writes in place
async fn run_hook(
    hook: &dyn PreRoutingHook,
    selection: &Selection<'_>,
    messages: Option<&[Message]>,
    input: Option<&Json>,
    request: &mut RequestMap,
) -> Result<Option<PreRoutingResponse>, RouterError> {
    let caller = selection.4;
    let pre_request = Request {
        authority: Authority {
            team_id: caller.and_then(team_id),
            proxy_admin: caller.is_some_and(auth_is_proxy_admin),
        },
        tags: tags_from_request_kwargs(Some(&prompt_object(selection.3)?), None),
        filter: matches!(
            selection.3.get("enable_tag_filtering"),
            Some(Json::Bool(true))
        ),
        compaction: is_native_compaction_call(),
    };
    let call = HookCall {
        model: selection.0,
        request_kwargs: request,
        messages,
        input,
        specific_deployment: selection.2.is_some(),
        request: &pre_request,
    };
    hook.pre_route(call, Some(&SelectionArm(selection)))
        .await
        .map_err(|error| hook_error(error, selection.0))
}

// the tier pins read the router's model list, whose lookup is lent only between awaits
fn settle(
    adapter: &RoutingAdapter,
    router: &ProxyRouter,
    answer: Option<PreRoutingResponse>,
    request: &mut RequestMap,
    responses_call: bool,
) -> Result<Option<Selected>, RouterError> {
    let snapshot = router.catalog_snapshot();
    let queries = router.catalog_queries(&snapshot);
    let support = DynSupport(adapter.config.params.as_ref());
    let target = TierTarget {
        lookup: &queries.lookup,
        support: &support,
    };
    apply(answer, request, &target, responses_call)
        .map_err(|error| RouterError::from(error.to_string()))
}

// the hook raises what its port raised, and its catalog lookup fails as the selection's own lookup does
fn hook_error(error: HookError, model: &str) -> RouterError {
    match error {
        HookError::Raised { class } => RouterError::from(class),
        HookError::Lookup(lookup) => selection_error(RoutingError::Catalog(lookup), Some(model)),
        HookError::Quality(_) | HookError::Adaptive(_) | HookError::Decision(_) => {
            RouterError::from(error.to_string())
        }
    }
}

// _get_tags_from_request_kwargs reads the metadata buckets, which the tag reader takes in the prompt crate's JSON
fn prompt_object(request: &RequestMap) -> Result<Object, RouterError> {
    serde_json::to_value(request)
        .and_then(serde_json::from_value)
        .map_err(|error| RouterError::from(format!("the request has no tag view: {error}")))
}

// the messages the hook handed back, in the JSON the deployment filters and the token count read
fn message_json(messages: Option<&[Message]>) -> Result<Json, RouterError> {
    let Some(listed) = messages else {
        return Ok(Json::Null);
    };
    serde_json::to_value(listed)
        .and_then(serde_json::from_value)
        .map_err(|error| {
            RouterError::from(format!("the routing messages have no JSON form: {error}"))
        })
}
