use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::pin::Pin;

use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;

use super::call::{Composition, Operation, Request};
use super::error::AzureProviderError;
use super::resolve::environment_reads;
use super::{Azure, call_request, prepared, text_headers};
use crate::operation::{OperationError, OperationRequest};
use crate::prepared::PreparedRequest;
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
