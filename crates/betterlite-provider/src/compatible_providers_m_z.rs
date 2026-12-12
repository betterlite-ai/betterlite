use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::openai_base_config::CatalogCapabilities;

use crate::compatible_providers::Compatible;
use crate::operation::{OperationError, OperationRequest, RequestKind};
use crate::prepared::PreparedRequest;
use crate::prepared::deployment::Deployment;

mod chat;
mod embedding;
mod identity;
mod support;
mod tests;

impl Compatible {
    pub const EXTENDED_SLUGS: &'static [&'static str] = &[
        "maritalk",
        "nadir",
        "ovhcloud",
        "moonshot",
        "morph",
        "nebius",
        "novita",
        "nscale",
        "sail",
        "v0",
        "wandb",
        "zai",
        "meta_llama",
        "sambanova",
    ];
}

// These leaves prepare bare requests, so a listed host runs its own execution only when the binding is theirs.
pub(crate) const fn owns(prepared: &PreparedRequest) -> bool {
    matches!(
        prepared,
        PreparedRequest::Chat(_) | PreparedRequest::Stream(_) | PreparedRequest::Embedding(_)
    )
}

// The kinds a listed host runs here; every other kind keeps B038's compatible binding.
pub(crate) fn prepare(
    provider: ProviderId,
    request: &OperationRequest,
    deployment: &Deployment,
    catalog: &CatalogCapabilities,
) -> Result<Option<PreparedRequest>, OperationError> {
    match request.kind() {
        RequestKind::Chat(chat) => {
            chat::prepare(provider, chat, deployment, catalog, false).map(Some)
        }
        RequestKind::Stream(chat) => {
            chat::prepare(provider, chat, deployment, catalog, true).map(Some)
        }
        RequestKind::Embedding(_) if embedding::handles(provider) => {
            embedding::prepare(provider, request, deployment, catalog).map(Some)
        }
        RequestKind::Embedding(_) | RequestKind::Other => Ok(None),
    }
}
