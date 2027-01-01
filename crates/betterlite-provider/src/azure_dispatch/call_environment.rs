use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::pin::Pin;

use betterlite_openai::completion_chat_bridge::reasoning::Capabilities;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_openai::text_completion_execution::http::headers::TextHeaders;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use http::HeaderName;

use super::call::{Composition, Operation, Request};
use super::error::AzureProviderError;
use super::resolve::environment_reads;
use super::{Azure, chat_call, compose, embedding_call, prepared, reply};
use crate::operation::{ChatOperation, OperationError, OperationRequest, RequestKind};
use crate::prepared::PreparedRequest;
use crate::prepared::body::headers::{insert_sources, text_sources};
use crate::prepared::deployment::Deployment;
use crate::provider::Provider;

mod tests;

impl Azure {
    // main.py reads each name when the call runs, so the reader's answers become this call's map and the copy holds no reader
    pub async fn call_composition(&self, request: &Request) -> Result<Composition, OperationError> {
        let startup: &Composition = &self.composition.0;
        let Some(live) = startup.live_secrets.as_ref() else {
            return Ok(Composition::clone(startup));
        };
        let (credentials, operation) = match request {
            Request::Chat(chat) => (&chat.credentials, Operation::Chat),
            Request::Text(text) => (&text.credentials, Operation::Text),
            Request::Embedding(embedding) => (&embedding.credentials, Operation::Embedding),
        };
        let mut environment = BTreeMap::new();
        for names in environment_reads(startup, credentials, operation)? {
            read_chain(live, names, &mut environment).await?;
        }
        Ok(Composition {
            environment,
            live_secrets: None,
            ..Composition::clone(startup)
        })
    }

    // The text route's chat reads the live environment first, then applies the request's own text headers.
    pub async fn prepare_chat(
        &self,
        chat: &ChatOperation,
        deployment: &Deployment,
        stream: bool,
        flags: Capabilities<'_>,
    ) -> Result<PreparedRequest, OperationError> {
        let input = chat_call(chat, deployment, stream, Some(flags))?;
        let composition = self.call_composition(&input).await?;
        prepared(&composition, input, chat.request.text_headers.as_deref())
    }
}

// LiteLLM's router passes its own stream default to a routed chat, so the chat body always carries the key
pub(super) fn call_request(
    request: &OperationRequest,
    deployment: &Deployment,
) -> Result<Request, OperationError> {
    match request.kind() {
        RequestKind::Chat(chat) => chat_call(chat, deployment, false, None),
        RequestKind::Stream(chat) => chat_call(chat, deployment, true, None),
        RequestKind::Embedding(embedding) => Ok(Request::Embedding(Box::new(embedding_call(
            embedding, deployment,
        )?))),
        RequestKind::Other => Err(reply::unsupported()),
    }
}

pub(super) fn text_headers(operation: &OperationRequest) -> Option<&TextHeaders> {
    match operation.kind() {
        RequestKind::Chat(chat) | RequestKind::Stream(chat) => chat.request.text_headers.as_deref(),
        RequestKind::Embedding(_) | RequestKind::Other => None,
    }
}

// Azure falls back to global headers only in the absence of caller headers.
pub(super) fn composed(
    composition: &Composition,
    request: Request,
    text: Option<&TextHeaders>,
) -> Result<PreparedRequest, OperationError> {
    let chat = matches!(request, Request::Chat(_));
    let Some(headers) = text.filter(|headers| chat && !headers.merged.is_empty()) else {
        return compose::prepare(composition, request)
            .map(compose::prepared_request)
            .map_err(OperationError::from);
    };
    let mut local = composition.clone();
    local.globals.headers = None;
    let mut plan = compose::prepare(&local, request)?;
    for name in headers.merged.keys() {
        HeaderName::try_from(name.as_str()).map_err(AzureProviderError::HeaderName)?;
    }
    insert_sources(&mut plan.http.headers, text_sources(headers))?;
    Ok(compose::prepared_request(plan))
}

// a text answer is kept as get_secret_str keeps it, empty included, and Python's `or` reads the next name while it is unset or empty
async fn read_chain(
    live: &LiveSecrets,
    names: &'static [&'static str],
    environment: &mut BTreeMap<String, String>,
) -> Result<(), AzureProviderError> {
    for name in names.iter().copied() {
        let answer = live
            .secret_if_text(name)
            .await
            .map_err(|source| AzureProviderError::SecretRead { name, source })?;
        if let Some(text) = answer {
            let filled = !text.is_empty();
            environment.insert(name.to_owned(), text);
            if filled {
                return Ok(());
            }
        }
    }
    Ok(())
}

// the workspace denies multiple_inherent_impl and provider.rs holds Provider's one inherent impl, so the live prepare lives on this trait
pub trait PrepareWithSecrets {
    fn prepare_with_secrets<'call>(
        &'call self,
        request: &'call OperationRequest,
        deployment: &'call mut Deployment,
        catalog: &'call CatalogCapabilities,
    ) -> Pin<Box<dyn Future<Output = Result<PreparedRequest, OperationError>> + Send + 'call>>;
}

impl PrepareWithSecrets for Provider {
    // an Azure call reads its environment through the live reader first; every other provider runs its credential stage over the caller's deployment, then the plain prepare
    fn prepare_with_secrets<'call>(
        &'call self,
        request: &'call OperationRequest,
        deployment: &'call mut Deployment,
        catalog: &'call CatalogCapabilities,
    ) -> Pin<Box<dyn Future<Output = Result<PreparedRequest, OperationError>> + Send + 'call>> {
        let Self::Azure(azure) = self else {
            return Box::pin(async move {
                self.credentials(request, deployment).await?;
                self.prepare(request, deployment, catalog)
            });
        };
        let call = match call_request(request, deployment) {
            Ok(call) => call,
            Err(error) => return Box::pin(ready(Err(error))),
        };
        Box::pin(async move {
            let composition = azure.call_composition(&call).await?;
            prepared(&composition, call, text_headers(request))
        })
    }
}
