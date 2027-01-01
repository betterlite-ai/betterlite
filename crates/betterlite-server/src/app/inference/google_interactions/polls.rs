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

use super::calls::{Configs, InteractionCalls};

pub(super) type Registry<Release> = BackgroundPollRegistry<InteractionLoggingObject<Release>>;
pub(super) type Polls<Release> = Mutex<HashMap<String, Arc<Registry<Release>>>>;
type FetchError = GetInteractionError<GoogleInteractionError>;

impl<Release: Clone> InteractionCalls<Release> {
    // acreate borrows a registry mutably across HTTP, so only publish it once the provider assigns an id.
    pub(super) fn track(&self, id: &str, registry: Registry<Release>) {
        let mut active = self.polls.lock().unwrap_or_else(PoisonError::into_inner);
        active.retain(|name, entry| entry.active_poll(name).is_some());
        if registry.active_poll(id).is_some() {
            active.insert(id.to_owned(), Arc::new(registry));
        }
    }

    pub(super) fn fetch(
        &self,
        configs: &Configs,
    ) -> FetchInteraction<InteractionLoggingObject<Release>, FetchError> {
        let studio = Arc::clone(&configs.studio);
        let vertex = Arc::clone(&configs.vertex);
        let tls = self.tls.clone();
        let proxy = Arc::clone(&self.state.shared.client.policy);
        Arc::new(move |context| {
            let mut clients = HttpClients::new(tls.clone(), Arc::clone(&proxy));
            let (config, provider) =
                match select_interactions_provider(Some(&context.custom_llm_provider)) {
                    Some(InteractionsProvider::VertexAi) => {
                        (Arc::clone(&vertex), ProviderId::VertexAi)
                    }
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
