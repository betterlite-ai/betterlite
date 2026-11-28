use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use betterlite_config::loader::EnvironmentLookup as _;
use betterlite_config::sections::azure_credentials::{DEFAULT_SCOPE, DeploymentSettings};
use betterlite_config::sections::foundry_credentials::{API_BASE_VAR, API_KEY_VAR};
use betterlite_foundry::chat::sources::NoSources;
use betterlite_http::proxy::ProxiedClient;
use betterlite_openai::openai_base_config::CatalogCapabilities;

use crate::azure_dispatch::call::Composition;
use crate::operation::{
    ChatOperation, OperationError, OperationRequest, OperationResult, RequestKind,
};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::provider::Adapter;
use crate::transform_retry::send_with_retry;

pub mod agents;
pub mod chat;
pub mod claude;
pub mod command_r;
pub mod credentials;
pub mod embedding;
pub mod post_call;
pub mod route;

#[cfg(any(test, feature = "testing"))]
pub mod fixtures;

mod tests;

// litellm.api_base, litellm.api_key and the AZURE_AI_* variables come from the caller's one composition
#[derive(Clone, Default)]
pub struct AzureAi {
    pub(crate) composition: Arc<Composition>,
}
// the composition is the environment the adapter reads, not its identity, and its values stay out of Debug output
impl fmt::Debug for AzureAi {
    #[cfg_attr(test, mutants::skip)]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AzureAi").finish_non_exhaustive()
    }
}
impl PartialEq for AzureAi {
    #[cfg_attr(test, mutants::skip)]
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}
impl Eq for AzureAi {}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AzureAiRequest;
pub struct AzureAiResult;
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AzureAiPrepared;

impl Adapter for AzureAi {
    const NAME: &'static str = "azure_ai";

    fn prepare(
        &self,
        request: &OperationRequest,
        deployment: &Deployment,
        _catalog: &CatalogCapabilities,
    ) -> Result<PreparedRequest, OperationError> {
        match request.kind() {
            RequestKind::Chat(operation) => {
                prepare_chat(operation, deployment, false, &self.composition)
            }
            RequestKind::Stream(operation) => {
                prepare_chat(operation, deployment, true, &self.composition)
            }
            // the embedding and agent calls run through their own composed entries, not this adapter
            RequestKind::Embedding(_) => Err(unsupported("embedding")),
            RequestKind::Other => Err(unsupported("provider")),
        }
    }

    async fn execute(
        &self,
        client: &ProxiedClient,
        prepared: &PreparedRequest,
        deployment: &Deployment,
    ) -> Result<Upstream, OperationError> {
        send_with_retry(client, prepared, deployment, self).await
    }

    fn decode(
        &self,
        prepared: &PreparedRequest,
        upstream: Upstream,
    ) -> Result<OperationResult, OperationError> {
        chat::decode::decode(prepared, upstream)
    }
}

fn prepare_chat(
    operation: &ChatOperation,
    deployment: &Deployment,
    stream: bool,
    composition: &Composition,
) -> Result<PreparedRequest, OperationError> {
    let environment_api_base = composition.environment.lookup(API_BASE_VAR);
    let environment_api_key = composition.secret(API_KEY_VAR);
    let call = chat::Call {
        model: &operation.model,
        request: &operation.request,
        extra_headers: None,
        headers: None,
        // get_llm_provider fills AZURE_AI_API_BASE before the branch reads litellm.api_base
        api_base: Some(deployment.api_base.as_str())
            .filter(|base| !base.is_empty())
            .or(environment_api_base.as_deref()),
        api_key: deployment.api_key.as_ref(),
        deployment,
        stream,
    };
    // the Entra token sources stay out of scope; only the module globals and the two AZURE_AI_* variables are read
    let environment = BTreeMap::new();
    let settings = DeploymentSettings {
        azure_ad_token: None,
        tenant_id: None,
        client_id: None,
        client_secret: None,
        azure_scope: String::from(DEFAULT_SCOPE),
        azure_username: None,
        azure_password: None,
    };
    let globals = credentials::Globals {
        api_base: composition.globals.api_base.as_deref(),
        api_key: composition.globals.api_key.as_ref(),
        environment_api_base: environment_api_base.as_deref(),
        environment_api_key: environment_api_key.as_ref(),
        headers: None,
        environment: &environment,
        credentials: &settings,
        refresh_enabled: false,
        sources: &NoSources,
        token_provider: None,
    };
    Ok(chat::prepare::prepare(&call, &globals)?.prepared)
}

fn unsupported(operation: &'static str) -> OperationError {
    OperationError::UnsupportedOperation {
        provider: String::from("azure_ai"),
        operation: String::from(operation),
    }
}
