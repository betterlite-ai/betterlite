use std::sync::Arc;

use betterlite_models::available_models::cache::CacheError;
use betterlite_models::available_models::listing::{ListingCredentials, ModelListing};
use betterlite_models::available_models::parameters::LiteLlmParams;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::key_digest::hashing::hash_token;
use betterlite_models::provider_metadata_factory::selection::ProviderModelMetadata;
use betterlite_provider::self_hosted_dispatch::error::LemonadeError;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::TryAcquireError;

use super::Listing;
use crate::state::auth_model_lists::ProviderListings;

pub(crate) struct Fetch {
    pub(crate) provider: ProviderId,
    pub(crate) cache_params: LiteLlmParams,
    pub(crate) api_key: Option<SecretString>,
    pub(crate) listings: Arc<ProviderListings>,
}

pub(crate) struct CachedEndpoint<'call> {
    pub(crate) provider: ProviderId,
    pub(crate) parameters: &'call LiteLlmParams,
    pub(crate) api_key: Option<&'call SecretString>,
    pub(crate) listings: &'call Arc<ProviderListings>,
    pub(crate) queue: &'call Listing<'call>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ListingError {
    #[error(transparent)]
    Cache(#[from] CacheError),
    #[error("provider listing request failed")]
    Endpoint(#[from] LemonadeError),
    #[error(transparent)]
    Key(#[from] serde_json::Error),
    #[error("the provider has no listing adapter")]
    MissingAdapter,
    #[error("provider listing has no answer for this deployment")]
    MissingAnswer,
    #[error("provider listing is busy")]
    Busy,
    #[error(transparent)]
    Worker(#[from] TryAcquireError),
}

impl ListingError {
    pub(super) fn warn(&self, provider: ProviderId) {
        // Providers can echo authorization headers in error messages and response bodies.
        let (category, status) = match self {
            Self::Endpoint(
                LemonadeError::Status { status, .. } | LemonadeError::StatusBody { status, .. },
            ) => ("http_status", Some(*status)),
            Self::Endpoint(LemonadeError::Request { .. }) => ("transport", None),
            Self::Endpoint(
                LemonadeError::Reply { .. }
                | LemonadeError::Shape
                | LemonadeError::Entry
                | LemonadeError::ChatReply { .. },
            ) => ("invalid_reply", None),
            Self::Cache(_) => ("cache", None),
            Self::Key(_) => ("identity", None),
            Self::MissingAdapter => ("adapter", None),
            Self::MissingAnswer => ("missing_answer", None),
            Self::Busy | Self::Worker(_) => ("busy", None),
        };
        tracing::warn!(%provider, category, status, "Error getting valid models");
    }
}

impl ModelListing for CachedEndpoint<'_> {
    type Error = ListingError;

    fn get_models(
        &self,
        _adapter: &ProviderModelMetadata,
        _credentials: ListingCredentials<'_>,
    ) -> Result<Vec<String>, Self::Error> {
        // Both the in-flight registry and AvailableModelsCache serialize their keys.
        let digest = self.api_key.map(|key| hash_token(key.expose_secret()));
        let mut cache_params = self.parameters.clone();
        let identity = serde_json::to_string(&(
            self.provider,
            &cache_params.model,
            &cache_params.api_base,
            &digest,
            &cache_params.api_version,
            cache_params.custom_llm_provider,
        ))?;
        cache_params.api_key = digest.map(SecretString::from);
        let fetch = Fetch {
            provider: self.provider,
            cache_params,
            api_key: self.api_key.cloned(),
            listings: Arc::clone(self.listings),
        };
        self.queue.record(hash_token(&identity), fetch)
    }
}
