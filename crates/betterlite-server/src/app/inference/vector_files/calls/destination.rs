use std::sync::{Arc, PoisonError};

use betterlite_config::sections::settings::JsonValue;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_server_ops::server_registries::vectors::VectorStores;
use opentelemetry::Context;
use secrecy::SecretString;

use super::arguments::bad_request;
use super::catalog::{ModelHint, Resolution, SELECTION};
use crate::state::ServerState;

#[derive(Clone, Default)]
struct StoreOverlay {
    model: Option<String>,
    base: Option<String>,
    key: Option<SecretString>,
}

pub(crate) struct Destinations {
    pub(super) stores: Arc<VectorStores>,
    configured: Vec<(String, StoreOverlay)>,
}

impl From<&ServerState> for Destinations {
    fn from(state: &ServerState) -> Self {
        let entries = &state.config.sections.vector_store_registry.stores;
        let configured = entries
            .iter()
            .filter_map(|entry| {
                let params = entry.litellm_params.as_ref()?;
                let id = text(params, "vector_store_id")?;
                let overlay = StoreOverlay {
                    model: text(params, "model").map(str::to_owned),
                    base: text(params, "api_base").map(str::to_owned),
                    key: text(params, "api_key").map(SecretString::from),
                };
                Some((id.to_owned(), overlay))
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
        let store = resolution
            .and_then(|_| text(args, "vector_store_id"))
            .and_then(|id| self.overlay(id))
            .unwrap_or_default();
        let invalid = || bad_request("invalid resolved vector file credentials".to_owned());
        if let Some(token) = text(args, SELECTION) {
            let mut hint = resolution
                .and_then(|scope| scope.take_applied(token))
                .ok_or_else(invalid)?;
            let model = text(args, "model");
            if model != hint.concrete_model.as_deref() {
                hint.target = store
                    .model
                    .filter(|name| Some(name.as_str()) == model)
                    .ok_or_else(invalid)?;
                hint.concrete_model = None;
            }
            hint.base = store.base.or(hint.base);
            if text(args, "api_base") != hint.base.as_deref()
                || (store.key.is_none() && args.contains_key("api_key"))
            {
                return Err(invalid());
            }
            hint.key = store.key.or(hint.key);
            return Ok(Some(hint));
        }
        if args.contains_key("api_base")
            && (store.base.is_none() || store.base.as_deref() != text(args, "api_base"))
        {
            return Err(bad_request("the request cannot set api_base".to_owned()));
        }
        Ok(None)
    }

    fn overlay(&self, id: &str) -> Option<StoreOverlay> {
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
                .map(|(_, fields)| fields.clone());
        };
        let params = store.litellm_params.as_ref()?;
        let get = |key: &str| params.get(key).and_then(JsonValue::as_str);
        Some(StoreOverlay {
            model: get("model").map(str::to_owned),
            base: get("api_base").map(str::to_owned),
            key: get("api_key").map(SecretString::from),
        })
    }
}
