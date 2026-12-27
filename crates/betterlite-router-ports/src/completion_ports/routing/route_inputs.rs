use std::mem::take;
use std::sync::{Arc, Mutex};

use betterlite_config::sections::router_weights::Group;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_prompts::arguments::json::{Json as PromptJson, Object};
use betterlite_prompts::message_content::Message;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_catalog::types::Authority;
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

use super::RoutingAdapter;
use super::eligibility::SyncRouteServices;
use crate::completion_ports::routing_helpers;
use crate::proxy_router::router::ProxyRouter;

pub(super) struct RouteShape<'route> {
    pub(super) specific_deployment: bool,
    pub(super) affinity: Option<&'route Mutex<AffinityRequest>>,
    pub(super) kind: RouteKind,
    // get_available_deployment omits async_callback_filter_deployments, so a blocking pick reads no prompt inputs
    pub(super) synchronous: bool,
}

// What one route of a selection's group owns, so its RouteRequest can borrow it.
pub(super) struct RouteInputs<'route> {
    pub(super) model: &'route str,
    pub(super) snapshot: Arc<DeploymentCatalog>,
    pub(super) facts: RequestFacts,
    pub(super) skipped: Vec<String>,
    // the messages and request kwargs the prompt affinity and routing plugin stages read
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
            authority: Authority::default(),
            environment: None,
            specific_deployment: self.shape.specific_deployment,
            affinity: self.shape.affinity,
            excluded_deployment_ids: &[],
            retry_skipped_deployment_ids: &self.skipped,
            scoped_weights: self.scoped.as_ref(),
        }
    }
}

// the setup a pick and a health probe share: the catalog snapshot, the request facts and the pool prepare resolves
pub(super) async fn prepared_route<'route>(
    adapter: &RoutingAdapter,
    router: &ProxyRouter,
    selection: &Selection<'route>,
    shape: RouteShape<'route>,
) -> Result<(RouteInputs<'route>, StrategyDispatch, Resolved), RouterError> {
    let snapshot = router.catalog_snapshot();
    let facts = adapter.route_facts(&snapshot, selection).await;
    let (prompt_messages, prompt_kwargs) = if shape.synchronous {
        (None, None)
    } else {
        let parsed_messages = typed_messages(selection.1, selection.3)?;
        let messages = if router.routing_groups.is_priority_group(selection.0) {
            None
        } else {
            parsed_messages
        };
        (messages, Some(request_kwargs(selection.3)?))
    };
    let services = shape
        .synchronous
        .then(|| SyncRouteServices(Arc::clone(&adapter.config.services)));
    let inputs = RouteInputs {
        model: selection.0,
        snapshot,
        facts,
        skipped: routing_helpers::skipped_ids(selection.3),
        prompt_messages,
        prompt_kwargs,
        scoped: routing_helpers::scoped_weights(router, selection),
        shape,
        services,
    };
    let (dispatch, resolved) = adapter.prepare_route(router, &inputs)?;
    Ok((inputs, dispatch, resolved))
}

// a health probe's kind makes the health filter drop the all-unhealthy pool a route keeps as a last resort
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
    // chat requests carry a messages arg; synthetic prompts pass message objects alone, while embedding inputs are plain values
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
    // prompt affinity reads provider fields after content, so the raw list content survives its JSON conversion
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

// system and developer messages declare str | list content, whose string and untyped entries the typed Message parts cannot hold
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

// the request map in the prompt crate's JSON type, which the route stages read their kwargs in
fn request_kwargs(request: &RequestMap) -> Result<Object, RouterError> {
    serde_json::to_value(request)
        .and_then(serde_json::from_value)
        .map_err(|error| {
            RouterError::from(format!(
                "the request could not be read as routing kwargs: {error}"
            ))
        })
}

#[cfg(test)]
mod tests {
    use crate::completion_ports::tests::support::two_deployments;
    use crate::completion_ports::tests::{
        EXPECTED_MESSAGE, UNTAGGED_CONTENT, adapter, weighted_request,
    };
    use betterlite_models::decisions::Json;
    use betterlite_sdk::router_completion::types::Selection;
    use rstest::rstest;
    #[rstest]
    #[case::missing_role(r#"[{"content":"hi"}]"#, 0_usize, "missing field `role`")]
    #[case::content_type(r#"[{"role":"user","content":17}]"#, 0_usize, UNTAGGED_CONTENT)]
    #[case::untyped(r#"[{"role":"user","content":[{}]}]"#, 0_usize, UNTAGGED_CONTENT)]
    #[case::only_non_objects("[7,8]", 0_usize, EXPECTED_MESSAGE)]
    #[case::second(r#"[{"role":"user","content":"hi"},7]"#, 1_usize, EXPECTED_MESSAGE)]
    #[tokio::test]
    async fn malformed_messages_are_reported_with_their_field(
        #[case] source: &str,
        #[case] index: usize,
        #[case] reason: &str,
    ) {
        let messages: Json = serde_json::from_str(source).unwrap();
        let routing = adapter(two_deployments());
        let request = weighted_request("chat", None);
        let selection = Selection("chat", &messages, None, &request, None, None);
        let error = routing.select(&selection).await.unwrap_err();
        let shown = error.to_string();
        assert!(shown.contains("request field messages"), "{shown}");
        let needle = format!("index {index}");
        assert!(shown.contains(needle.as_str()), "{shown}");
        assert!(shown.contains(reason), "{shown}");
    }
}
