use std::sync::Arc;

use async_trait::async_trait;
use axum::body::to_bytes;
use betterlite_auth::auth_context_sources::router_settings::{
    hierarchical_router_settings, parse_router_settings_value,
};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::managed_store_access::error::UNABLE_TO_VALIDATE_DETAIL;
use betterlite_models::decisions::Json;
use betterlite_models::full_model_metadata::parameters::SupportedParameterSource as _;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_provider::api::chat_params::ChatParams;
use serde::Deserialize;
use tokio_util::task::TaskTracker;

use super::key::StepKey;
use crate::api::vector_search_routes::registry::{RegistryError, Stores};
use crate::pre_call::failure::PreCallFailure;
use crate::pre_call::key::PreCallKey as _;
use crate::pre_call::ports::{RouterSettingsSource, StreamOptionsCheck, VectorStoreAccess};
use crate::proxy_router::router::ProxyRouter;
use crate::state::ServerState;
use crate::state::shared::routed_stores;

// the refusal bodies the store check writes are a detail string or a small error envelope
const REFUSAL_BODY_LIMIT: usize = 0x0001_0000;
const INTERNAL_STATUS: u16 = 500;

#[derive(Deserialize)]
struct Refusal {
    detail: String,
}

// B10014's assert_user_can_access_vector_store_id over the vector routes' store registry, rows and grant lookups
pub(super) struct ManagedStores {
    pub(super) stores: Result<Stores, RegistryError>,
}

#[async_trait]
impl VectorStoreAccess<StepKey> for ManagedStores {
    async fn assert_access(&self, store_id: &str, key: &StepKey) -> Result<(), PreCallFailure> {
        let Ok(stores) = self.stores.as_ref() else {
            return Err(PreCallFailure::Http {
                status: INTERNAL_STATUS,
                detail: JsonValue::String(UNABLE_TO_VALIDATE_DETAIL.to_owned()),
            });
        };
        let mut registration = JsonMap::new();
        let Err(refused) = stores
            .overlay(&mut registration, store_id, Some(&key.auth))
            .await
        else {
            return Ok(());
        };
        let status = refused.status().as_u16();
        let body = to_bytes(refused.into_body(), REFUSAL_BODY_LIMIT)
            .await
            .unwrap_or_default();
        let detail = serde_json::from_slice::<Refusal>(&body).map_or_else(
            |_error| String::from(UNABLE_TO_VALIDATE_DETAIL),
            |refusal| refusal.detail,
        );
        Err(PreCallFailure::Http {
            status,
            detail: JsonValue::String(detail),
        })
    }
}

// B881's _get_hierarchical_router_settings: the key's own settings, else its team's through the cached team lookup
pub(super) struct HierarchicalSettings {
    pub(super) state: Arc<ServerState>,
    pub(super) tasks: TaskTracker,
}

#[async_trait]
impl RouterSettingsSource<StepKey> for HierarchicalSettings {
    async fn router_settings(&self, key: &StepKey) -> Result<Option<JsonMap>, PreCallFailure> {
        let stored = key
            .key_router_settings()
            .and_then(|settings| serde_json::from_value::<Json>(settings.clone()).ok());
        let state = &self.state;
        let ports = state.virtual_key_auth.central_ports.install(
            state,
            || routed_stores(state),
            &self.tasks,
        );
        let resolved = match ports {
            Some(installed) => {
                let teams = installed.team_lookup.as_ref();
                hierarchical_router_settings(stored.as_ref(), key.team_id(), teams).await
            }
            None => parse_router_settings_value(stored.as_ref()),
        };
        let Some(settings) = resolved else {
            return Ok(None);
        };
        match serde_json::to_value(&settings) {
            Ok(JsonValue::Object(fields)) => Ok(Some(fields)),
            Ok(
                JsonValue::Null
                | JsonValue::Bool(_)
                | JsonValue::Number(_)
                | JsonValue::String(_)
                | JsonValue::Array(_),
            )
            | Err(_) => Ok(None),
        }
    }
}

// B175's get_supported_openai_params over the serving router's resolver and cost map
pub(super) struct StreamOptions {
    pub(super) router: Option<Arc<ProxyRouter>>,
}

impl StreamOptionsCheck for StreamOptions {
    fn supports(&self, litellm_model: &str) -> bool {
        let Some(router) = self.router.as_ref() else {
            return false;
        };
        // ChatGPTConfig and GithubCopilotConfig list the whole OpenAI chat parameter set, stream_options included
        let subscription = litellm_model
            .split_once('/')
            .is_some_and(|(provider, _)| matches!(provider, "chatgpt" | "github_copilot"));
        if subscription {
            return true;
        }
        let cost_snapshot = router.lookup.model_cost.load();
        let resolution = router.lookup.resolution(&cost_snapshot);
        let parameters = ChatParams {
            resolution: &resolution,
            cost_map: &router.cost_map_snapshot(),
        };
        match parameters.supported_openai_params(litellm_model, None) {
            Ok(listed) => {
                listed.is_some_and(|names| names.contains(&String::from("stream_options")))
            }
            Err(never) => match never {},
        }
    }
}
