use super::RoutingAdapter;
use super::eligibility::SyncRouteServices;
use crate::completion_ports::errors::{EXCLUDED_IDS, RETRY_SKIPPED};
use crate::completion_ports::routing_helpers::{self, RoutingView};
use crate::completion_ports::strategy_switch::Settled;
use crate::proxy_router::router::ProxyRouter;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::router_weights::Group;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_prompts::arguments::json::{Json as PromptJson, Object};
use betterlite_prompts::message_content::Message;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::context::tag_routing::TagInputs;
use betterlite_router::deployment_catalog::types::Authority;
use betterlite_router::model_group_usage::access_filter::KeyGrants;
use betterlite_router::responses_affinity::history::AffinityRequest;
use betterlite_router::router_core::pipeline::Resolved;
use betterlite_router::router_core::route::{
    PromptInputs, RouteContext, RouteKind, RoutePolicy, RouteRequest,
};
use betterlite_router::router_core::services::RouteServices;
use betterlite_router::router_predicates::params::ParamSupport;
use betterlite_router::static_eligibility::request::RequestFacts;
use betterlite_router::static_eligibility::tokens::TokenLimits;
use betterlite_router::strategy_dispatch::service::StrategyDispatch;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::{RouterError, Selection};
use std::mem::take;
use std::sync::{Arc, Mutex};
pub(super) struct RouteShape<'route> {
    // Moderation keeps text in kwargs for classification but supplies no input to the window check.
    pub(super) input: Option<&'route Json>,
    pub(super) specific_deployment: bool,
    pub(super) affinity: Option<&'route Mutex<AffinityRequest>>,
    pub(super) kind: RouteKind,
    pub(super) synchronous: bool,
    pub(super) settled: Settled,
}
pub(super) struct RouteInputs<'route> {
    pub(super) model: &'route str,
    pub(super) grants: Option<KeyGrants>,
    authority: Authority<'route>,
    pub(super) snapshot: Arc<DeploymentCatalog>,
    pub(super) facts: RequestFacts,
    pub(super) tags: Option<TagInputs>,
    pub(super) excluded: Vec<String>,
    pub(super) skipped: Vec<String>,
    pub(super) prompt_messages: Option<Vec<Message>>,
    pub(super) prompt_kwargs: Option<Object>,
    pub(super) scoped: Option<Group>,
    pub(super) shape: RouteShape<'route>,
    services: Option<SyncRouteServices>,
}
impl RouteInputs<'_> {
    pub(super) fn request(&self) -> RouteRequest<'_> {
        RouteRequest {
            model: self.model,
            facts: &self.facts,
            authority: self.authority,
            environment: None,
            specific_deployment: self.shape.specific_deployment,
            affinity: self.shape.affinity,
            excluded_deployment_ids: &self.excluded,
            retry_skipped_deployment_ids: &self.skipped,
            scoped_weights: self.scoped.as_ref(),
        }
    }
}
pub(super) async fn prepared_route<'route>(
    adapter: &RoutingAdapter,
    router: &ProxyRouter,
    selection: &Selection<'route>,
    shape: RouteShape<'route>,
) -> Result<(RouteInputs<'route>, StrategyDispatch, Resolved), RouterError> {
    let snapshot = router.catalog_snapshot();
    let indexes = Arc::clone(&shape.settled.indexes);
    let facts = route_facts(adapter, &snapshot, selection, shape.input).await;
    let (prompt_messages, prompt_kwargs) = if shape.synchronous {
        (None, None)
    } else {
        let parsed_messages = typed_messages(selection.1, selection.3)?;
        let messages = if indexes.routing_groups.is_priority_group(selection.0) {
            None
        } else {
            parsed_messages
        };
        (messages, Some(request_kwargs(selection.3)?))
    };
    let services = shape
        .synchronous
        .then(|| SyncRouteServices(Arc::clone(&adapter.config.services)));
    let mut inputs = RouteInputs {
        model: selection.0,
        grants: routing_helpers::caller_grants(selection),
        authority: Authority {
            team_id: selection.4.and_then(team_id),
            proxy_admin: selection.4.is_some_and(auth_is_proxy_admin),
        },
        snapshot,
        facts,
        tags: None,
        excluded: routing_helpers::skipped_ids(selection.3, EXCLUDED_IDS),
        skipped: routing_helpers::skipped_ids(selection.3, RETRY_SKIPPED),
        prompt_messages,
        prompt_kwargs,
        scoped: routing_helpers::scoped_weights(&indexes, selection),
        shape,
        services,
    };
    let (dispatch, resolved) = adapter.prepare_route(router, &mut inputs, &indexes, selection.3)?;
    Ok((inputs, dispatch, resolved))
}
async fn route_facts(
    adapter: &RoutingAdapter,
    snapshot: &DeploymentCatalog,
    selection: &Selection<'_>,
    input: Option<&Json>,
) -> RequestFacts {
    let mut facts = routing_helpers::facts_for(selection, input);
    if adapter.config.enable_pre_call_checks
        && !facts.compaction_pending
        && (facts.messages.is_some() || facts.input.is_some())
    {
        facts.input_token_count =
            routing_helpers::pre_call_tokens(&adapter.config, snapshot, selection, &facts).await;
    }
    facts
}
pub(super) fn resolved_tags(
    adapter: &RoutingAdapter,
    view: RoutingView<'_>,
    kwargs: &RequestMap,
    kind: RouteKind,
) -> Result<Option<TagInputs>, RouterError> {
    let Some(group) = view.tag_group.filter(|_| kind != RouteKind::Blocking) else {
        return Ok(None);
    };
    let startup = adapter.config.services.tag_policy();
    let applied = view.router.applied_settings();
    let tags = TagInputs::from_request(group.name.into_inner(), kwargs, startup, &applied)?;
    Ok(Some(tags))
}

pub(super) fn route_context<'route>(
    adapter: &'route RoutingAdapter,
    request: &'route RouteRequest<'route>,
    inputs: &'route RouteInputs<'_>,
) -> RouteContext<'route> {
    let limits: &(dyn TokenLimits + Sync) = adapter.config.limits.as_ref();
    let params: &(dyn ParamSupport + Sync) = adapter.config.params.as_ref();
    let services: &dyn RouteServices = match &inputs.services {
        Some(services) => services,
        None => adapter.config.services.as_ref(),
    };
    RouteContext {
        request,
        services,
        limits,
        params,
        policy: RoutePolicy {
            tags: inputs.tags.as_ref(),
            enable_pre_call_checks: adapter.config.enable_pre_call_checks,
            drop_params: adapter.config.drop_params,
            prompt: PromptInputs {
                messages: inputs.prompt_messages.as_deref(),
                request_kwargs: inputs.prompt_kwargs.as_ref(),
            },
            kind: inputs.shape.kind,
        },
        clients: None,
        catalog: Some(inputs.snapshot.as_ref()),
    }
}
pub(crate) fn typed_messages(
    messages: &Json,
    request: &RequestMap,
) -> Result<Option<Vec<Message>>, RouterError> {
    let Json::List(items) = messages else {
        return Ok(None);
    };
    let message_context = request.contains_key("messages")
        || (!items.is_empty()
            && items.iter().all(|item| {
                matches!(
                    item,
                    Json::Object(fields) if matches!(fields.get("role"), Some(Json::Text(_)))
                )
            }));
    if !message_context {
        return Ok(None);
    }
    let mut converted = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        converted.push(typed_message(item, index)?);
    }
    Ok(Some(converted))
}
fn typed_message(item: &Json, index: usize) -> Result<Message, RouterError> {
    let Some(raw) = system_list_content(item) else {
        return deserialize_message(item, index);
    };
    let typed_parts = raw.iter().all(|part| {
        matches!(
            part,
            Json::Object(object) if matches!(object.get("type"), Some(Json::Text(_)))
        )
    });
    if typed_parts {
        return deserialize_message(item, index);
    }
    let Json::Object(fields) = item else {
        return deserialize_message(item, index);
    };
    let mut shaped = JsonObject::new();
    for (key, value) in fields {
        let normalized = if key == "content" {
            normalized_system_content(raw)
        } else {
            value.clone()
        };
        shaped.insert(key.clone(), normalized);
    }
    let mut message = deserialize_message(&Json::Object(shaped), index)?;
    let preserved: PromptJson = serde_json::to_value(raw)
        .and_then(serde_json::from_value)
        .map_err(|error| invalid_message(index, &error))?;
    message
        .provider_specific_fields
        .insert(String::from("content"), preserved);
    Ok(message)
}
fn deserialize_message(item: &Json, index: usize) -> Result<Message, RouterError> {
    serde_json::to_value(item)
        .and_then(serde_json::from_value)
        .map_err(|error| invalid_message(index, &error))
}
fn system_list_content(item: &Json) -> Option<&[Json]> {
    let Json::Object(fields) = item else {
        return None;
    };
    let system_role = matches!(
        fields.get("role"),
        Some(Json::Text(role)) if role == "system" || role == "developer"
    );
    if !system_role {
        return None;
    }
    let Some(Json::List(items)) = fields.get("content") else {
        return None;
    };
    Some(items.as_slice())
}
fn normalized_system_content(raw: &[Json]) -> Json {
    let untyped = raw.iter().any(|item| match item {
        Json::Text(_) => false,
        Json::Object(part) => !matches!(part.get("type"), Some(Json::Text(_))),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) => true,
    });
    if untyped {
        return Json::List(Vec::new());
    }
    let mut converted = raw.to_vec();
    for item in &mut converted {
        let Json::Text(text) = item else {
            continue;
        };
        let mut part = JsonObject::new();
        part.insert(String::from("type"), Json::Text(String::from("text")));
        part.insert(String::from("text"), Json::Text(take(text)));
        *item = Json::Object(part);
    }
    Json::List(converted)
}
fn invalid_message(index: usize, error: &serde_json::Error) -> RouterError {
    RouterError::from(format!(
        "the request field messages has an invalid message at index {index}: {error}"
    ))
}
pub(super) fn request_kwargs(request: &RequestMap) -> Result<Object, RouterError> {
    serde_json::to_value(request)
        .and_then(serde_json::from_value)
        .map_err(|error| {
            RouterError::from(format!(
                "the request could not be read as routing kwargs: {error}"
            ))
        })
}
