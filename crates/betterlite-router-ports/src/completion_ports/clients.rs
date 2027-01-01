use std::sync::Arc;
use std::sync::PoisonError;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::request_pricing::entry::build_custom_pricing_entry;
use betterlite_router::automatic_router_pipeline::FORWARDED_PARAMS_KEY;
use betterlite_router::deployment_clients::clients::{
    CachedClient, CachedClients, ClientDeployment, ClientKind, ClientLookup,
};
use betterlite_router::deployment_clients::guard::{DeploymentSlot as GuardSlot, LimitSource};
use betterlite_router::deployment_clients::request::{DeploymentView, RequestContext};
use betterlite_router::fallback_attempts::metadata::router_metadata_key;
use betterlite_router::pre_routing_registry::attempt::Forwarded;
use betterlite_router::tag_routing::request::ROUTING_REQUEST_TAGS_KEY;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::DeploymentClients;
use betterlite_sdk::router_completion::types::{Deployment, DeploymentSlot, RouterError};

use super::error_classes::parallel_limit_error;
use super::errors::{EXCLUDED_IDS, RETRY_SKIPPED, integer, list, object, text};
use crate::call_ports::deployments::GenericDeploymentsAdapter;
use crate::router_source::RouterSource;

fn stream_rates(deployment: &Deployment, request: &RequestMap, mut prices: JsonObject) -> Json {
    let provider = text(&prices, "litellm_provider").unwrap_or("openai");
    let mut rates = build_custom_pricing_entry(provider, &deployment.litellm_params, None);
    rates.extend(build_custom_pricing_entry(provider, request, None));
    let seconds = ["input_cost_per_second", "output_cost_per_second"];
    if rates.contains_key("input_cost_per_token") && rates.contains_key("output_cost_per_token")
        || rates.contains_key("cost_per_second")
        || seconds.iter().any(|key| rates.contains_key(*key))
    {
        prices.extend(rates);
    }
    Json::Object(prices)
}
pub const TEXT_PRICING: &str = "_router_text_pricing";
pub const ASYNC_TEXT_ATTEMPT: &str = "_routed_async_text";

// B303's cached clients and deployment slot plus the kwargs update with the chosen deployment.
pub struct ClientsConfig {
    pub clients: Arc<CachedClients>,
    pub default_max_parallel_requests: Option<i64>,
}

pub struct ClientsAdapter {
    pub source: Arc<dyn RouterSource>,
    pub config: Arc<ClientsConfig>,
}
#[derive(Clone, Copy)]
pub(crate) enum RequestUpdateMode {
    Completion,
    Generic,
}

struct HeldSlot {
    _guard: GuardSlot,
}
// Consuming the box drops the guard and returns capacity, just as cancellation does.
impl DeploymentSlot for HeldSlot {
    fn release(self: Box<Self>) {}
}

pub(crate) fn tags_from(value: Option<&Json>) -> Vec<String> {
    if let Some(Json::List(items)) = value {
        items
            .iter()
            .filter_map(|item| {
                if let Json::Text(tag) = item {
                    Some(tag.clone())
                } else {
                    None
                }
            })
            .collect()
    } else {
        Vec::new()
    }
}

fn update_deployment(
    context: &mut RequestContext,
    deployment: &Deployment,
    mode: RequestUpdateMode,
) {
    let model = text(&deployment.litellm_params, "model").unwrap_or_default();
    let deployment_tags = tags_from(deployment.litellm_params.get("tags"));
    let deployment_tools = list(&deployment.litellm_params, "tools");
    let view = DeploymentView {
        model_name: &deployment.model_name,
        model,
        api_base: deployment.litellm_params.get("api_base"),
        model_info: &deployment.model_info,
        tags: &deployment_tags,
        credential_name: text(&deployment.litellm_params, "litellm_credential_name")
            .filter(|name| !matches!(mode, RequestUpdateMode::Generic) || !name.is_empty()),
        tools: &deployment_tools,
        tool_choice: deployment
            .litellm_params
            .get("tool_choice")
            .filter(|value| {
                !matches!(mode, RequestUpdateMode::Generic) || !matches!(*value, Json::Null)
            }),
    };
    context.update(&view);
}

pub(crate) fn take_parameter_names(request: &mut RequestMap, field: &str) -> Option<Vec<String>> {
    let Json::List(keys) = request.shift_remove(field)? else {
        return None;
    };
    let names = keys
        .into_iter()
        .filter_map(|key| {
            if let Json::Text(name) = key {
                Some(name)
            } else {
                None
            }
        })
        .collect();
    Some(names)
}

pub(crate) fn update_request(
    deployment: &Deployment,
    request: &mut RequestMap,
    metadata_key: &str,
    mode: RequestUpdateMode,
) {
    request.shift_remove(EXCLUDED_IDS);
    request.shift_remove(RETRY_SKIPPED);
    // Marker defaults only fill gaps in the selected deployment's parameters.
    if let Some(names) = take_parameter_names(request, FORWARDED_PARAMS_KEY) {
        Forwarded(names).before_deployment(request, &deployment.litellm_params);
    }
    let metadata = object(request, metadata_key);
    let request_tags = tags_from(metadata.get("tags"));
    let tools = list(request, "tools");
    let mut context = RequestContext {
        tags: request_tags.clone(),
        metadata,
        model_info: object(request, "model_info"),
        tools: if tools.is_empty() { None } else { Some(tools) },
        tool_choice: request.get("tool_choice").cloned(),
    };
    update_deployment(&mut context, deployment, mode);
    if matches!(mode, RequestUpdateMode::Generic)
        && !context.metadata.contains_key(ROUTING_REQUEST_TAGS_KEY)
    {
        let tags = request_tags.into_iter().map(Json::Text).collect();
        context
            .metadata
            .insert(ROUTING_REQUEST_TAGS_KEY.to_owned(), Json::List(tags));
    }
    request.insert(metadata_key.to_owned(), Json::Object(context.metadata));
    request.insert(String::from("model_info"), Json::Object(context.model_info));
    if let Some(merged) = context.tools {
        request.insert(String::from("tools"), Json::List(merged));
    }
    if let Some(choice) = context.tool_choice {
        request.insert(String::from("tool_choice"), choice);
    }
}

fn client_object(client: &CachedClient, deployment: &Deployment, kind: ClientKind) -> Json {
    let kind_name = match kind {
        ClientKind::Sync => "sync",
        ClientKind::Async => "async",
    };
    let entries = [
        ("model_id", Json::Text(client.model_id.clone())),
        ("model_group", Json::Text(client.model_group.clone())),
        ("api_base", Json::Text(client.api_base.clone())),
        ("stream", Json::Bool(client.stream)),
        ("client_type", Json::Text(String::from(kind_name))),
        (
            "api_key",
            deployment
                .litellm_params
                .get("api_key")
                .cloned()
                .unwrap_or(Json::Null),
        ),
    ];
    let mut fields = JsonObject::new();
    for (key, value) in entries {
        fields.insert(String::from(key), value);
    }
    Json::Object(fields)
}

impl ClientsAdapter {
    fn lookup_client(
        &self,
        kind: ClientKind,
        deployment: &Deployment,
        request: &RequestMap,
    ) -> Json {
        if self.source.current().is_err() {
            return Json::Null;
        }
        let lookup = ClientLookup {
            model_id: text(&deployment.model_info, "id").unwrap_or_default(),
            stream: matches!(request.get("stream"), Some(Json::Bool(true))),
            api_key: None,
        };
        let destination = ClientDeployment {
            model_group: &deployment.model_name,
            api_base: text(&deployment.litellm_params, "api_base").unwrap_or_default(),
        };
        let client = self
            .config
            .clients
            .openai_client(kind, &lookup, &destination);
        client_object(&client, deployment, kind)
    }

    fn acquire_slot(
        &self,
        deployment: &Deployment,
    ) -> Result<Option<Box<dyn DeploymentSlot>>, RouterError> {
        let _router = self.source.current()?;
        let Some(model_id) = text(&deployment.model_info, "id") else {
            return Ok(None);
        };
        let source = LimitSource {
            max_parallel_requests: deployment
                .litellm_params
                .get("max_parallel_requests")
                .and_then(integer),
            rpm: deployment.litellm_params.get("rpm").and_then(integer),
            tpm: deployment.litellm_params.get("tpm").and_then(integer),
            default_max_parallel_requests: self.config.default_max_parallel_requests,
        };
        let found =
            self.config
                .clients
                .max_parallel_requests(model_id, &deployment.model_name, source);
        let Some(limit) = found.limit else {
            return Ok(None);
        };
        match limit.acquire() {
            Ok(slot) => Ok(Some(Box::new(HeldSlot { _guard: slot }))),
            Err(error) => Err(parallel_limit_error(&error)),
        }
    }
}

impl DeploymentClients for ClientsAdapter {
    fn update(&self, deployment: &Deployment, request: &mut RequestMap) -> Result<(), RouterError> {
        let router = self.source.current()?;
        let key = router_metadata_key(text(request, "original_function"));
        let text_attempt = request.shift_remove(ASYNC_TEXT_ATTEMPT);
        let stream = request
            .get("stream")
            .or_else(|| deployment.litellm_params.get("stream"));
        if text_attempt == Some(Json::Bool(true)) && stream == Some(&Json::Bool(true)) {
            let id = text(&deployment.model_info, "id").unwrap_or_default();
            let guard = router.registry.lock();
            let registry = guard.unwrap_or_else(PoisonError::into_inner);
            let prices = object(&registry.model_cost, id);
            drop(registry);
            let effective = stream_rates(deployment, request, prices);
            request.insert(TEXT_PRICING.to_owned(), effective);
        }
        // Both failure logging and the exception stamp read the effective model_info.
        let adjusted = GenericDeploymentsAdapter::credential_deployment(deployment, request, key)?;
        let active = adjusted.as_ref().unwrap_or(deployment);
        update_request(active, request, key, RequestUpdateMode::Completion);
        Ok(())
    }

    fn sync_client(&self, deployment: &Deployment, request: &RequestMap) -> Json {
        self.lookup_client(ClientKind::Sync, deployment, request)
    }

    fn async_client(&self, deployment: &Deployment, request: &RequestMap) -> Json {
        self.lookup_client(ClientKind::Async, deployment, request)
    }

    fn slot(
        &self,
        deployment: &Deployment,
        _request: &RequestMap,
    ) -> Result<Option<Box<dyn DeploymentSlot>>, RouterError> {
        self.acquire_slot(deployment)
    }
}
