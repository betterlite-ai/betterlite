use std::sync::{Arc, PoisonError};

use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_router::deployment_credentials::selection::is_deployment_blocked;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_server_ops::server_registries::vectors::VectorStores;
use secrecy::SecretString;
use subtle::ConstantTimeEq as _;

use super::arguments::bad_request;
use super::text;
use crate::proxy_router::handle::RouterHandle;
use crate::state::ServerState;

pub(crate) struct Destinations {
    pub(super) stores: Arc<VectorStores>,
    configured: Vec<(String, Option<String>)>,
    router: Arc<RouterHandle>,
}

pub(crate) struct ModelHint {
    pub(crate) group: String,
    pub(super) key: Option<SecretString>,
}

impl From<&ServerState> for Destinations {
    fn from(state: &ServerState) -> Self {
        let entries = &state.config.sections.vector_store_registry.stores;
        let configured = entries
            .iter()
            .filter_map(|entry| {
                let params = entry.litellm_params.as_ref()?;
                let id = text(params, "vector_store_id")?;
                let base = text(params, "api_base").map(str::to_owned);
                Some((id.to_owned(), base))
            })
            .collect();
        Self {
            stores: Arc::clone(&state.shared.vector_stores),
            configured,
            router: Arc::clone(&state.shared.router),
        }
    }
}

impl Destinations {
    // Resolution runs before the SDK boundary, so verify its overlay against the same store or deployment.
    pub(crate) fn resolve(&self, args: &RequestMap) -> Result<Option<ModelHint>, GenericError> {
        if args.contains_key("base_url") {
            return Err(bad_request("the request cannot set base_url".to_owned()));
        }
        let Some(value) = args.get("api_base") else {
            return Ok(None);
        };
        if let Json::Text(base) = value {
            if let Some(id) = text(args, "vector_store_id")
                && self.matches_store(id, base)
            {
                return Ok(None);
            }
            if let Some(hint) = self.model_hint(args, base) {
                return Ok(Some(hint));
            }
        }
        Err(bad_request("the request cannot set api_base".to_owned()))
    }

    fn matches_store(&self, id: &str, base: &str) -> bool {
        let live = self
            .stores
            .stores
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(store) = live.as_ref().and_then(|registry| registry.store_by_id(id)) else {
            return self
                .configured
                .iter()
                .find(|(store_id, _)| store_id == id)
                .and_then(|(_, url)| url.as_deref())
                == Some(base);
        };
        store
            .litellm_params
            .as_ref()
            .and_then(|params| params.get("api_base"))
            .and_then(JsonValue::as_str)
            == Some(base)
    }

    fn model_hint(&self, args: &RequestMap, base: &str) -> Option<ModelHint> {
        let model = text(args, "model")?;
        let catalog = self.router.get()?.catalog_snapshot();
        let row = catalog.models.iter().find(|row| {
            let params = &row.litellm_params;
            !is_deployment_blocked(row)
                && text(params, "model") == Some(model)
                && text(params, "api_base") == Some(base)
                && matches_key(args, params)
        })?;
        Some(ModelHint {
            group: row.model_name.clone(),
            key: text(&row.litellm_params, "api_key").map(|key| SecretString::from(key.to_owned())),
        })
    }
}

fn matches_key(args: &RequestMap, params: &RequestMap) -> bool {
    // The file catalog normally strips api_key from the hint before processing.
    let Some(value) = args.get("api_key") else {
        return true;
    };
    let Json::Text(key) = value else {
        return false;
    };
    text(params, "api_key")
        .is_some_and(|expected| bool::from(expected.as_bytes().ct_eq(key.as_bytes())))
}
