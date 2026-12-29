use std::sync::Arc;

use betterlite_logging::{
    datadog_llm_obs::values::as_text, logging_state::pricing::takes_custom_pricing,
};
use betterlite_models::{
    decisions::Json, metadata::identity::Mode, model_registration::JsonObject,
    request_pricing::entry::build_custom_pricing_entry,
};
use betterlite_router::deployment_clients::clients::{
    CachedClient, CachedClients, ClientDeployment, ClientKind, ClientLookup,
};
use betterlite_router::deployment_clients::guard::{DeploymentSlot as GuardSlot, LimitSource};
use betterlite_router::deployment_clients::request::{DeploymentView, RequestContext};
use betterlite_router::fallback_attempts::metadata::router_metadata_key;
use betterlite_router::tag_routing::request::ROUTING_REQUEST_TAGS_KEY;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::DeploymentClients;
use betterlite_sdk::router_completion::types::{Deployment, DeploymentSlot, RouterError};

use super::error_classes::parallel_limit_error;
use super::errors::{EXCLUDED_IDS, RETRY_SKIPPED, integer, list, object, text};
use crate::call_ports::deployments::GenericDeploymentsAdapter;
use crate::router_source::RouterSource;

pub const ASYNC_TEXT_ATTEMPT: &str = "_routed_async_text";
pub const TEXT_PRICING: &str = "_router_text_pricing";

fn text_pricing(deployment: &Deployment, request: &RequestMap, model: &str) -> Option<JsonObject> {
    let defaults = &deployment.litellm_params;
    let drop_key = "additional_drop_params";
    let drops = request.get(drop_key).or_else(|| defaults.get(drop_key));
    if matches!(drops, Some(Json::List(paths)) if paths.iter().filter_map(as_text).any(|path| path == "stream"))
    {
        return None;
    }
    let info = &deployment.model_info;
    let provider = model.split_once('/').map_or("openai", |(name, _)| name);
    let rates = |fields| build_custom_pricing_entry(provider, fields, None);
    let mut prices = rates(info);
    let mut merged = rates(defaults);
    prices.extend(merged.clone());
    merged.extend(rates(request));
    let custom = takes_custom_pricing(&prices) || takes_custom_pricing(&merged);
    let seconds = ["input_cost_per_second", "output_cost_per_second"];
    if merged.contains_key("input_cost_per_token") && merged.contains_key("output_cost_per_token")
        || merged.contains_key("cost_per_second")
        || seconds.iter().any(|key| merged.contains_key(*key))
    {
        prices.extend(merged);
    }
    let id = info.get("id").cloned().unwrap_or(Json::Null);
    let mut plan = JsonObject::from([
        ("router_model_id".to_owned(), id),
        ("custom_pricing".to_owned(), Json::Bool(custom)),
        ("prices".to_owned(), Json::Object(prices)),
    ]);
    let nested = object(&object(request, "litellm_metadata"), "model_info");
    if let Some(base) = [request, defaults, info, &nested]
        .iter()
        .find_map(|source| text(source, "base_model"))
    {
        plan.insert("base_model".to_owned(), Json::Text(base.to_owned()));
    }
    Some(plan)
}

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
            .filter_map(|item| as_text(item).map(str::to_owned))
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
pub(crate) fn update_request(
    deployment: &Deployment,
    request: &mut RequestMap,
    metadata_key: &str,
    mode: RequestUpdateMode,
) {
    request.shift_remove(EXCLUDED_IDS);
    request.shift_remove(RETRY_SKIPPED);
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
    let params = &deployment.litellm_params;
    let key = params.get("api_key").cloned().unwrap_or(Json::Null);
    let entries = [
        ("model_id", Json::Text(client.model_id.clone())),
        ("model_group", Json::Text(client.model_group.clone())),
        ("api_base", Json::Text(client.api_base.clone())),
        ("stream", Json::Bool(client.stream)),
        ("client_type", Json::Text(String::from(kind_name))),
        ("api_key", key),
    ];
    Json::Object(JsonObject::from(
        entries.map(|(name, value)| (name.to_owned(), value)),
    ))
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
        let streaming = text_attempt == Some(Json::Bool(true)) && stream == Some(&Json::Bool(true));
        let adjusted = if streaming {
            GenericDeploymentsAdapter::credential_deployment(deployment, request, key)?
        } else {
            None
        };
        let active = adjusted.as_ref().unwrap_or(deployment);
        update_request(active, request, key, RequestUpdateMode::Completion);
        if !streaming {
            return Ok(());
        }
        let params = &active.litellm_params;
        let model = text(params, "model").unwrap_or_default();
        let Some(mut plan) = text_pricing(active, request, model) else {
            return Ok(());
        };
        // Keep chat streams on the selected text attempt so the provider and wrapper share its options.
        let bare = model.strip_prefix("openai/").unwrap_or(model);
        let catalog = router.lookup.resolution().catalog;
        let custom = "custom_llm_provider";
        let provider = text(request, custom).or_else(|| text(params, custom));
        if let Some(meta) = catalog.metadata(bare)
            && matches!(provider, None | Some("openai"))
            && (meta.provider, meta.mode) == ("openai", Some(Mode::Chat))
        {
            plan.insert("chat".to_owned(), Json::Bool(true));
            request.insert("model".to_owned(), Json::Text(bare.to_owned()));
            let transport = Json::Text("text-completion-openai".to_owned());
            request.insert(custom.to_owned(), transport);
        }
        request.insert(TEXT_PRICING.to_owned(), Json::Object(plan));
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
