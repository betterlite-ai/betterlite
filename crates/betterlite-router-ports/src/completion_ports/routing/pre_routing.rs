use std::sync::Arc;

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
use betterlite_router::compaction_executor::is_native_compaction_call;
use betterlite_router::complexity_placement::error::TierPlacementError;
use betterlite_router::complexity_placement::params_on_request::{
    TierTarget, pin_tier_params_onto_request,
};
use betterlite_router::deployment_catalog::types::Authority;
use betterlite_router::pre_routing_registry::Request;
use betterlite_router::responses_affinity::history::typed_messages;
use betterlite_router::router_core::error::RoutingError;
use betterlite_router::router_core::pipeline::select::{
    RouteMessages, SelectError, SelectRoute, select,
};
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router::tag_routing::request::tags_from_request_kwargs;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::picked::Picked;
use betterlite_sdk::router_completion::types::{Deployment, RouterError, Selection};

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

// The pick over the model and messages the selection settles on, lent to the encrypted content affinity check, which hands back the keys it rewrote
struct SelectionRoute<'route, 'request> {
    adapter: &'route RoutingAdapter,
    router: &'route Arc<ProxyRouter>,
    selection: &'route Selection<'request>,
}

#[async_trait]
impl SelectRoute for SelectionRoute<'_, '_> {
    type Routed = (Deployment, RequestMap);
    type Error = RouterError;

    fn pin(
        &self,
        model: &str,
        tier_params: &JsonMap,
        request_kwargs: &mut JsonMap,
        responses_call: bool,
    ) -> Result<bool, TierPlacementError> {
        let snapshot = self.router.catalog_snapshot();
        let queries = self.router.catalog_queries(&snapshot);
        let support = DynSupport(self.adapter.config.params.as_ref());
        let target = TierTarget {
            lookup: &queries.lookup,
            support: &support,
        };
        pin_tier_params_onto_request(&target, model, tier_params, request_kwargs, responses_call)
    }

    async fn route(
        &self,
        model: &str,
        messages: RouteMessages<'_>,
        request_kwargs: &JsonMap,
    ) -> Result<(Deployment, RequestMap), RouterError> {
        let selection = self.selection;
        let replaced = match messages {
            RouteMessages::Own => None,
            RouteMessages::Replaced(listed) => Some(message_json(listed)?),
        };
        let routed = Selection(
            model,
            replaced.as_ref().unwrap_or(selection.1),
            selection.2,
            request_kwargs,
            selection.4,
            selection.5,
        );
        let services = self.adapter.config.services.as_ref();
        let parts = AffinityParts::lend(services, routed.3, routed.1);
        let deployment = self
            .adapter
            .pick(&routed, parts.as_ref().map(|held| &held.lent))
            .await?;
        // LiteLLM rebinds only its local messages to the hook's own list, so the call keeps request_kwargs["messages"] and only the strip of that reaches it
        let edits = match parts {
            None => RequestMap::new(),
            Some(held) if replaced.is_some() => held.request_edits()?,
            Some(held) => held.edits()?,
        };
        Ok((deployment, edits))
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

// Router.async_get_available_deployment: the five strategies with an async pick select through the router's one entry, and the sync facade's strategies route the call as it came
pub(super) async fn select_editing(
    adapter: &RoutingAdapter,
    selection: &Selection<'_>,
) -> Result<Picked, RouterError> {
    // the source reconciles the optional checks with the applied list first, so the lend reads the check a fresh update_settings set
    let router = adapter.source.current()?;
    let hooked = HOOKED_STRATEGIES.contains(&adapter.config.strategy);
    if !hooked || adapter.config.services.pre_routing().is_none() {
        arm_by_table(selection).await?;
    }
    let ports = SelectionRoute {
        adapter,
        router: &router,
        selection,
    };
    if hooked {
        return entry_pick(&ports).await;
    }
    let own = RouteMessages::Own;
    let (deployment, edits) = ports.route(selection.0, own, selection.3).await?;
    Ok(Picked {
        deployment,
        edits,
        removed: Vec::new(),
    })
}

// The router's selection entry over the selection's own copy of the request, which the hook, the stamp, the pins and the restore write in place
async fn entry_pick(ports: &SelectionRoute<'_, '_>) -> Result<Picked, RouterError> {
    let selection = ports.selection;
    let mut request = selection.3.clone();
    let messages = typed_messages(Some(selection.1));
    let pre_request = pre_routing_request(selection)?;
    let call = HookCall {
        model: selection.0,
        request_kwargs: &mut request,
        messages: messages.as_deref(),
        input: selection
            .3
            .get("input")
            .filter(|value| **value != Json::Null),
        specific_deployment: selection.2.is_some(),
        request: &pre_request,
    };
    let arm = SelectionArm(selection);
    let services = ports.adapter.config.services.as_ref();
    let selected = select(services, call, Some(&arm), ports).await;
    let (deployment, filtered) = selected.map_err(|error| select_error(error, selection.0))?;
    let (mut edits, removed) = request_writes(selection.3, &request);
    edits.extend(filtered);
    Ok(Picked {
        deployment,
        edits,
        removed,
    })
}

// the keys the entry set or changed on its copy of the request, and the ones it popped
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

// the caller's team and role, the request's tags and the native compaction flag the strategies read
fn pre_routing_request<'request>(
    selection: &Selection<'request>,
) -> Result<Request<'request>, RouterError> {
    let caller = selection.4;
    Ok(Request {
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
    })
}

// the hook raises what its port raised, its catalog lookup fails as the selection's own lookup does, and the route's own error passes through
fn select_error(error: SelectError<RouterError>, model: &str) -> RouterError {
    match error {
        SelectError::Hook(HookError::Raised { class }) => RouterError::from(class),
        SelectError::Hook(HookError::Lookup(lookup)) => {
            selection_error(RoutingError::Catalog(lookup), Some(model))
        }
        SelectError::Hook(
            HookError::Quality(_) | HookError::Adaptive(_) | HookError::Decision(_),
        )
        | SelectError::Pins(_) => RouterError::from(error.to_string()),
        SelectError::Route(routed) => routed,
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
