use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_core::api::interactions::utils::selection::{
    InteractionsProvider, select_interactions_provider,
};
use betterlite_http::interactions::base::clients::HttpClients;
use betterlite_http::interactions::base::{Logging, Params, RequestHeaders};
use betterlite_http::interactions::get::asynchronous::async_get_interaction;
use betterlite_http::interactions::get::{GetInteractionError, GetInteractionRequest};
use betterlite_interactions::polling::host::FetchInteraction;
use betterlite_interactions::polling::registry::BackgroundPollRegistry;
use betterlite_logging::logging_interactions::completion::InteractionLoggingObject;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_vertex::studio_interactions::config::error::GoogleInteractionError;

use super::Resources;
use super::calls::Configs;
use crate::app::spend::budget::InteractionRelease;

pub(crate) type Registry = BackgroundPollRegistry<InteractionLoggingObject<InteractionRelease>>;
pub(crate) type Polls = Mutex<HashMap<String, Arc<Registry>>>;
type FetchError = GetInteractionError<GoogleInteractionError>;

impl Resources {
    pub(crate) fn clients(&self) -> HttpClients {
        HttpClients::new(
            self.tls.clone(),
            Arc::clone(&self.server.shared.client.policy),
        )
    }

    // Publish a registry only after the provider has assigned an interaction id.
    pub(crate) fn track(&self, id: &str, registry: Registry) {
        let mut active = self.polls.lock().unwrap_or_else(PoisonError::into_inner);
        active.retain(|name, entry| entry.active_poll(name).is_some());
        if registry.active_poll(id).is_some() {
            active.insert(id.to_owned(), Arc::new(registry));
        }
    }

    pub(crate) fn fetch(
        &self,
        configs: &Configs,
    ) -> FetchInteraction<InteractionLoggingObject<InteractionRelease>, FetchError> {
        let studio = Arc::clone(&configs.studio);
        let vertex = Arc::clone(&configs.vertex);
        let tls = self.tls.clone();
        let proxy = Arc::clone(&self.server.shared.client.policy);
        Arc::new(move |context| {
            let mut clients = HttpClients::new(tls.clone(), Arc::clone(&proxy));
            let selected = select_interactions_provider(Some(&context.custom_llm_provider));
            let (config, provider) = match selected {
                Some(InteractionsProvider::VertexAi) => (Arc::clone(&vertex), ProviderId::VertexAi),
                Some(InteractionsProvider::GoogleAiStudio) | None => {
                    (Arc::clone(&studio), ProviderId::Gemini)
                }
            };
            let mut params = Params::new();
            if let Some(base) = context.api_base {
                params.insert("api_base".to_owned(), JsonValue::Text(base));
            }
            let id = context.interaction_id;
            let key = context.api_key;
            Box::pin(async move {
                let request = GetInteractionRequest {
                    interaction_id: &id,
                    provider,
                    api_key: key.as_ref(),
                    litellm_params: &params,
                    extra_headers: RequestHeaders::new(),
                    timeout: None,
                };
                async_get_interaction(
                    config.as_ref(),
                    &mut clients,
                    &mut Logging::default(),
                    None,
                    &request,
                )
                .await
            })
        })
    }
}
