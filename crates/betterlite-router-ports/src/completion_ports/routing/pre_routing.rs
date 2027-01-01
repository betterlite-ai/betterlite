use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_prompts::message_content::Message;
use betterlite_router::automatic_router_pipeline::error::HookError;
use betterlite_router::automatic_router_pipeline::seams::CompactionArm;
use betterlite_router::compaction_executor::is_native_compaction_call;
use betterlite_router::complexity_placement::params_on_request::{
    TierTarget, pin_tier_params_onto_request,
};
use betterlite_router::pre_routing_registry::Request;
use betterlite_router::router_core::error::RoutingError;
use betterlite_router::router_core::pipeline::select::{
    Hooked, Routed, RoutedMessages, SelectError, SelectionCall, SelectionRoute, select,
};
use betterlite_router::router_core::route::RouteKind;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::tag_routing::request::tags_from_request_kwargs;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::CallCompaction;
use betterlite_sdk::router_completion::types::{Deployment, Picked, RouterError, Selection};

use super::RoutingAdapter;
use super::route_inputs::{RouteShape, authority, request_kwargs, typed_messages};
use crate::completion_ports::affinity_parts::AffinityParts;
use crate::completion_ports::error_classes::selection_error;
use crate::completion_ports::reasoning::DynSupport;
use crate::completion_ports::strategy_switch::Settled;
use crate::proxy_router::router::ProxyRouter;

// B10553's arming table, which arms a call by its requested group when no pre-routing hook arms it
pub(super) async fn table_arm(selection: &Selection<'_>) -> Result<(), RouterError> {
    if let Some(handle) = selection.5 {
        handle
            .arm(selection.0, selection.3, selection.1, selection.4)
            .await?;
    }
    Ok(())
}

// B021's CompactionArm over the call's handle: the selected strategy's registered name finds the arming entry, else the requested group
struct SelectionArm<'call> {
    handle: &'call dyn CallCompaction,
    selection: &'call Selection<'call>,
}

#[async_trait]
impl CompactionArm for SelectionArm<'_> {
    // the hook hands on the caller's own messages, which the selection already lends as the request's list
    async fn arm(
        &self,
        model: Option<&str>,
        _messages: Option<&[Message]>,
    ) -> Result<(), ErrorClass> {
        let selection = self.selection;
        let group = model.unwrap_or(selection.0);
        self.handle
            .arm(group, selection.3, selection.1, selection.4)
            .await
            .map_err(|error| error.class)
    }
}

// the router one async pick runs over once its hook ran
pub(super) struct AdapterRoute<'call> {
    pub(super) adapter: &'call RoutingAdapter,
    pub(super) router: &'call ProxyRouter,
    pub(super) selection: &'call Selection<'call>,
    pub(super) settled: &'call Settled,
}

#[async_trait]
impl SelectionRoute for AdapterRoute<'_> {
    type Answer = (Deployment, RequestMap);
    type Error = RouterError;

    fn pin(
        &self,
        model: &str,
        tier_params: &JsonMap,
        request_kwargs: &mut JsonMap,
        responses_call: bool,
    ) -> Result<bool, RouterError> {
        let snapshot = self.router.catalog_snapshot();
        let queries = self
            .router
            .catalog_queries(&snapshot, &self.settled.indexes);
        let support = DynSupport(self.adapter.config.params.as_ref());
        let target = TierTarget {
            lookup: &queries.lookup,
            support: &support,
        };
        pin_tier_params_onto_request(&target, model, tier_params, request_kwargs, responses_call)
            .map_err(|error| RouterError::from(error.to_string()))
    }

    // the healthy-deployment filters read the hook's model, messages and request, and the affinity check rewrites that request
    async fn route(&self, routed: Routed<'_>) -> Result<(Deployment, RequestMap), RouterError> {
        let messages = match routed.messages {
            RoutedMessages::Caller => self.selection.1.clone(),
            RoutedMessages::Hooked(Some(rows)) => {
                serde_json::from_value(serde_json::to_value(rows)?)?
            }
            RoutedMessages::Hooked(None) => Json::Null,
        };
        let request = routed.request_kwargs;
        let selection = Selection(
            routed.model,
            &messages,
            self.selection.2,
            request,
            self.selection.4,
            self.selection.5,
        );
        let services = self.adapter.config.services.as_ref();
        let parts = AffinityParts::lend(services, request, &messages);
        let shape = RouteShape {
            specific_deployment: selection.2.is_some(),
            affinity: parts.as_ref().map(|held| &held.lent),
            kind: RouteKind::Selection,
            synchronous: false,
            settled: self.settled,
        };
        let deployment = self.adapter.pick(self.router, &selection, shape).await?;
        let edits = parts.map_or_else(|| Ok(RequestMap::new()), AffinityParts::edits)?;
        Ok((deployment, edits))
    }
}

impl AdapterRoute<'_> {
    // Router.async_get_available_deployment for the five strategies with an async selector: the hook, then the route
    pub(super) async fn hooked(&self) -> Result<Picked, RouterError> {
        let selection = self.selection;
        let hook = self.adapter.config.services.pre_routing();
        if hook.is_none() {
            table_arm(selection).await?;
        }
        let held = hook
            .and(selection.5)
            .map(|handle| SelectionArm { handle, selection });
        let messages = typed_messages(selection.1, selection.3)?;
        let request = hook_request(selection)?;
        let call = SelectionCall {
            model: selection.0,
            messages: messages.as_deref(),
            input: selection
                .3
                .get("input")
                .filter(|value| !matches!(value, Json::Null)),
            specific_deployment: selection.2.is_some(),
            request: &request,
        };
        let hooked = Hooked {
            hook,
            arm: held.as_ref().map(|found| -> &dyn CompactionArm { found }),
        };
        let mut written = selection.3.clone();
        let (deployment, affinity_edits) = select(hooked, call, &mut written, self)
            .await
            .map_err(|error| hook_failure(error, selection.0))?;
        let (mut edits, removed) = request_writes(selection.3, written);
        edits.extend(affinity_edits);
        Ok(Picked {
            deployment,
            edits,
            removed,
        })
    }
}

// the caller's authority, tags and tag filtering flag, which the hook's strategy lookup reads
fn hook_request<'call>(selection: &Selection<'call>) -> Result<Request<'call>, RouterError> {
    let kwargs = request_kwargs(selection.3)?;
    Ok(Request {
        authority: authority(selection),
        tags: tags_from_request_kwargs(Some(&kwargs), None),
        filter: matches!(
            selection.3.get("enable_tag_filtering"),
            Some(Json::Bool(true))
        ),
        compaction: is_native_compaction_call(),
    })
}

// the keys the hook, the stamp and the pins set on the request, and the ones they took off it
fn request_writes(before: &RequestMap, after: RequestMap) -> (RequestMap, Vec<String>) {
    let removed = before
        .keys()
        .filter(|key| !after.contains_key(*key))
        .cloned()
        .collect();
    let edits = after
        .into_iter()
        .filter(|(key, value)| before.get(key) != Some(value))
        .collect();
    (edits, removed)
}

fn hook_failure(error: SelectError<RouterError>, model: &str) -> RouterError {
    match error {
        SelectError::Route(failure) => failure,
        SelectError::Hook(HookError::Raised { class }) => RouterError::from(class),
        SelectError::Hook(HookError::Lookup(lookup)) => {
            selection_error(RoutingError::Catalog(lookup), Some(model))
        }
        SelectError::Hook(
            failure @ (HookError::Quality(_) | HookError::Adaptive(_) | HookError::Decision(_)),
        ) => RouterError::from(failure.to_string()),
    }
}
