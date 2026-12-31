use std::sync::{Arc, PoisonError};

use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_server_ops::server_registries::vectors::VectorStores;
use opentelemetry::Context;

use super::arguments::bad_request;
use super::catalog::{ModelHint, Resolution};
use super::text;
use crate::state::ServerState;

pub(crate) struct Destinations {
    pub(super) stores: Arc<VectorStores>,
    configured: Vec<(String, Option<String>)>,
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
        }
    }
}

impl Destinations {
    pub(crate) fn resolve(&self, args: &RequestMap) -> Result<Option<ModelHint>, GenericError> {
        if args.contains_key("base_url") {
            return Err(bad_request("the request cannot set base_url".to_owned()));
        }
        let context = Context::current();
        let resolution = context.get::<Resolution>();
        if let Some(scope) = resolution
            && let Some(hint) = scope
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
            && text(args, "model").is_some()
        {
            if text(args, "model") != Some(hint.model.as_str())
                || text(args, "api_base") != hint.base.as_deref()
                || args.contains_key("api_key")
            {
                return Err(bad_request(
                    "invalid resolved vector file credentials".to_owned(),
                ));
            }
            return Ok(Some(hint));
        }
        let Some(value) = args.get("api_base") else {
            return Ok(None);
        };
        if resolution.is_some()
            && let Json::Text(base) = value
            && let Some(id) = text(args, "vector_store_id")
            && self.matches_store(id, base)
        {
            return Ok(None);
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
}
