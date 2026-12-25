use betterlite_context::chat_config_selection::tags::ChatConfigTag;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::chat::ChatMessage;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use secrecy::SecretString;
use std::mem;

use crate::compatible_providers::Compatible;
use crate::compatible_providers::dispatch::Context;
use crate::model_hub_dispatch::CustomPromptTable;
use crate::operation::{OperationError, OperationRequest, RequestKind};
use crate::prepared::PreparedRequest;
use crate::prepared::deployment::Deployment;
use crate::provider::credentials::Purpose;

pub mod audio;
mod chat;
pub(crate) mod credentials;
mod embedding;
mod identity;
mod support;
mod tests;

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
        RequestKind::Chat(_) | RequestKind::Stream(_) => {
            chat::prepare(provider, request, deployment, catalog, None)
                .map(|sent| Some(sent.request))
        }
        RequestKind::Embedding(embedding) if embedding::handles(provider) => {
            embedding::prepare(provider, request, embedding, deployment, catalog).map(Some)
        }
        RequestKind::Embedding(_) | RequestKind::Other => Ok(None),
    }
}

pub struct ChatCall<'call, Client, Session, Encoding, Logger> {
    pub context: Context<Client, ChatConfigTag, Session>,
    pub encoding: Encoding,
    pub custom_prompt_dict: Option<&'call CustomPromptTable>,
    pub logger_fn: Option<Logger>,
}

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

    // A native handler may return a pending call or a stream. Nadir posts that handle before anyone polls it.
    pub fn dispatch_chat<Client, Session, Encoding, Logger, Handler, Post, Output>(
        self,
        mut call: ChatCall<'_, Client, Session, Encoding, Logger>,
        handler: Handler,
        post_call: Post,
    ) -> Result<Output, OperationError>
    where
        Handler: FnOnce(
            ProviderId,
            &ChatCall<'_, Client, Session, Encoding, Logger>,
            PreparedRequest,
        ) -> Result<Output, OperationError>,
        Post: FnOnce(&[ChatMessage], Option<&SecretString>, &Output),
    {
        let provider = self.provider;
        let Some(custom) = identity::custom_defaults(provider, Purpose::Chat) else {
            return Err(OperationError::UnknownProvider {
                provider: provider.to_string(),
            });
        };
        // Direct SDK dispatch bypasses the async credential step even when it carries regional settings.
        if call.context.deployment.regional.is_some() {
            identity::unstaged_base(&mut call.context.deployment, custom)?;
        }
        let sent = chat::prepare(
            provider,
            &call.context.operation,
            &call.context.deployment,
            &call.context.catalog,
            Some(mem::take(&mut call.context.headers)),
        )?;
        call.context.deployment = sent.deployment;
        call.context.headers = sent.headers;
        call.context.provider_config =
            (provider == ProviderId::Ovhcloud).then_some(ChatConfigTag::OvhCloudChat);
        if provider != ProviderId::Nadir {
            call.context.shared_session = None;
        }
        if provider == ProviderId::Maritalk {
            call.context.client = None;
            call.context.acompletion = false;
        } else {
            call.custom_prompt_dict = None;
            call.logger_fn = None;
        }
        let response = handler(provider, &call, sent.request)?;
        if provider == ProviderId::Nadir {
            post_call(
                sent.messages,
                call.context.deployment.api_key.as_ref(),
                &response,
            );
        }
        Ok(response)
    }
}
