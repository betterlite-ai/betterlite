use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::response::{IntoResponse, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::model_catalog_lookup::error::LookupError;
use betterlite_router::model_catalog_lookup::lookup::CatalogLookup;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_passthrough::passthrough_processor::{PassthroughCall, PassthroughProcessor};
use secrecy::ExposeSecret as _;

use crate::api::llm_api_exception::LlmApiAnswer;
use crate::api::proxy_endpoint_support::ModelNameCatalog;
use crate::app::edge::layers::error_map::ProxyFailure;
use crate::bedrock_llm_route::BedrockRouter;
use crate::passthrough_route_helpers::models::RouterModels;
use crate::router_views::RouterViews;

// what _handle_llm_api_exception raised: a ProxyException for openai_exception_handler, an HTTPException for FastAPI's handler
#[derive(Debug)]
pub struct Answered(pub LlmApiAnswer);

impl IntoResponse for Answered {
    fn into_response(self) -> Response {
        match self.0 {
            LlmApiAnswer::Proxy(exception) => ProxyFailure(*exception).into_response(),
            LlmApiAnswer::Status(answer) => answer.into_response(),
        }
    }
}

// B7324's processor for B3620's model path, its raised exception kept for the edge handlers to answer
pub struct AnsweredProcessor<Processor> {
    pub processor: Arc<Processor>,
}

#[async_trait]
impl<Processor> PassthroughProcessor<UserAPIKeyAuth, Arc<dyn BedrockRouter>>
    for AnsweredProcessor<Processor>
where
    Processor: PassthroughProcessor<UserAPIKeyAuth, Arc<dyn BedrockRouter>, Error = LlmApiAnswer>
        + Send
        + Sync,
{
    type Error = Answered;

    async fn process_passthrough(
        &self,
        call: PassthroughCall<UserAPIKeyAuth, Arc<dyn BedrockRouter>>,
    ) -> Result<Response, Answered> {
        self.processor
            .process_passthrough(call)
            .await
            .map_err(Answered)
    }
}

// llm_router is read per request, so a router the database sync installs later is the one asked
pub struct RouterCatalog {
    pub views: Arc<RouterViews>,
}

impl RouterCatalog {
    // with no router installed every list is empty, which both read sites treat as llm_router being None
    fn asked<Answer, Query>(&self, query: Query) -> Result<Vec<Answer>, LookupError>
    where
        Query: FnOnce(&CatalogLookup<'_>) -> Result<Vec<Answer>, LookupError>,
    {
        let Some(view) = self.views.current() else {
            return Ok(Vec::new());
        };
        let snapshot = view.router.catalog_snapshot();
        let indexes = view.router.indexes_snapshot();
        query(&view.router.catalog_queries(&snapshot, &indexes).lookup)
    }
}

impl ModelNameCatalog for RouterCatalog {
    fn model_names(&self) -> Result<Vec<String>, LookupError> {
        // the bare name, as ModelNameCatalog asks it of CatalogLookup
        self.asked(|lookup| lookup.get_model_names(None))
    }
}

impl RouterModels for RouterCatalog {
    fn group_deployments(&self, group: &str) -> Result<Vec<DeploymentSpec>, LookupError> {
        self.asked(|lookup| lookup.get_model_list(Some(group), None))
    }
}

// get_secret_str over the server's lookup, so a key management system answers the region before the environment
pub struct SecretEnvironment {
    pub secrets: Arc<SecretLookup>,
    pub environment: Arc<BTreeMap<String, String>>,
}

impl EnvironmentLookup for SecretEnvironment {
    fn lookup(&self, name: &str) -> Option<String> {
        match self.secrets.get_secret_str(&self.environment, name, None) {
            Ok(found) => found.map(|value| value.expose_secret().to_owned()),
            Err(error) => {
                tracing::warn!(%error, secret = name, "the AWS region could not be read");
                None
            }
        }
    }
}
