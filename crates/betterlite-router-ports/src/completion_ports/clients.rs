use std::sync::Arc;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_clients::clients::{
    CachedClient, CachedClients, ClientDeployment, ClientKind, ClientLookup,
};
use betterlite_router::deployment_clients::guard::{DeploymentSlot as GuardSlot, LimitSource};
use betterlite_router::deployment_clients::request::{DeploymentView, RequestContext};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::DeploymentClients;
use betterlite_sdk::router_completion::types::{Deployment, DeploymentSlot, RouterError};

use super::errors::{RETRY_SKIPPED, current, integer_field, metadata_key, object, text};
use crate::router_source::RouterSource;

// B303's cached clients and deployment slot plus the kwargs update with the chosen deployment.
pub struct ClientsConfig {
    pub clients: Arc<CachedClients>,
    pub default_max_parallel_requests: Option<i64>,
}

pub struct ClientsAdapter {
    source: Arc<dyn RouterSource>,
    config: Arc<ClientsConfig>,
}

struct HeldSlot(Option<GuardSlot>);

impl DeploymentSlot for HeldSlot {
    fn release(mut self: Box<Self>) {
        drop(self.0.take());
    }
}

fn tags_from(value: Option<&Json>) -> Vec<String> {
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

fn list_from(fields: &JsonObject, key: &str) -> Vec<Json> {
    if let Some(Json::List(items)) = fields.get(key) {
        items.clone()
    } else {
        Vec::new()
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
    #[must_use]
    pub fn new(source: Arc<dyn RouterSource>, config: Arc<ClientsConfig>) -> Self {
        Self { source, config }
    }

    fn lookup_client(
        &self,
        kind: ClientKind,
        deployment: &Deployment,
        request: &RequestMap,
    ) -> Json {
        if current(self.source.as_ref()).is_err() {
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

    fn acquire_slot(&self, deployment: &Deployment) -> Option<Box<dyn DeploymentSlot>> {
        if current(self.source.as_ref()).is_err() {
            return None;
        }
        let model_id = text(&deployment.model_info, "id")?;
        let source = LimitSource {
            max_parallel_requests: integer_field(
                &deployment.litellm_params,
                "max_parallel_requests",
            ),
            rpm: integer_field(&deployment.litellm_params, "rpm"),
            tpm: integer_field(&deployment.litellm_params, "tpm"),
            default_max_parallel_requests: self.config.default_max_parallel_requests,
        };
        let found =
            self.config
                .clients
                .max_parallel_requests(model_id, &deployment.model_name, source);
        let limit = found.limit?;
        match limit.acquire() {
            Ok(slot) => Some(Box::new(HeldSlot(Some(slot)))),
            Err(error) => {
                tracing::warn!("the deployment slot could not be acquired: {error}");
                None
            }
        }
    }
}

impl DeploymentClients for ClientsAdapter {
    fn update(&self, deployment: &Deployment, request: &mut RequestMap) -> Result<(), RouterError> {
        let _router = current(self.source.as_ref())?;
        let metadata_key = metadata_key(request);
        let metadata = object(request, metadata_key);
        let tools = list_from(request, "tools");
        let mut context = RequestContext {
            tags: tags_from(metadata.get("tags")),
            metadata,
            model_info: object(request, "model_info"),
            tools: if tools.is_empty() { None } else { Some(tools) },
            tool_choice: request.get("tool_choice").cloned(),
        };
        let model = text(&deployment.litellm_params, "model").unwrap_or_default();
        let deployment_tags = tags_from(deployment.litellm_params.get("tags"));
        let deployment_tools = list_from(&deployment.litellm_params, "tools");
        let view = DeploymentView {
            model_name: &deployment.model_name,
            model,
            api_base: deployment.litellm_params.get("api_base"),
            model_info: &deployment.model_info,
            tags: &deployment_tags,
            credential_name: text(&deployment.litellm_params, "litellm_credential_name"),
            tools: &deployment_tools,
            tool_choice: deployment.litellm_params.get("tool_choice"),
        };
        context.update(&view);
        request.insert(
            String::from(metadata_key),
            Json::Object(context.metadata.clone()),
        );
        request.insert(String::from("model_info"), Json::Object(context.model_info));
        if let Some(tools) = context.tools {
            request.insert(String::from("tools"), Json::List(tools));
        }
        if let Some(choice) = context.tool_choice {
            request.insert(String::from("tool_choice"), choice);
        }
        request.shift_remove(RETRY_SKIPPED);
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
    ) -> Option<Box<dyn DeploymentSlot>> {
        self.acquire_slot(deployment)
    }
}
