use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use axum::response::{IntoResponse, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::model_catalog_lookup::error::LookupError;
use betterlite_router::model_catalog_lookup::lookup::CatalogLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_server_passthrough::passthrough_processor::{PassthroughCall, PassthroughProcessor};
use secrecy::ExposeSecret as _;
use tokio::sync::Semaphore;
use tokio::time::timeout;
use tokio_util::task::TaskTracker;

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

// the three names B3621's routes read, in _resolve_aws_passthrough_region's order
const REGION_NAMES: [&str; 3] = ["AWS_REGION_NAME", "AWS_REGION", "AWS_DEFAULT_REGION"];
// a secret manager read runs on the blocking pool, and a stuck one must not hold the request
const REGION_WAIT: Duration = Duration::from_secs(10);

// get_secret_str over the live lookup and environment, read before each request so a reload is seen at once
pub struct LiveRegions {
    pub secrets: LiveSecrets,
    pub resolved: RwLock<BTreeMap<String, String>>,
    pub tasks: TaskTracker,
    pub slots: Arc<Semaphore>,
}

impl LiveRegions {
    pub async fn refresh(&self, bedrock: bool) {
        let names: &[&str] = if bedrock {
            &["AWS_REGION_NAME"]
        } else {
            &REGION_NAMES
        };
        let mut resolved = BTreeMap::new();
        for &name in names {
            match timeout(REGION_WAIT, self.read(name)).await {
                Ok(Some(value)) => {
                    resolved.insert(name.to_owned(), value);
                }
                Ok(None) => {}
                Err(_elapsed) => {
                    tracing::warn!(secret = name, "the AWS region lookup timed out");
                }
            }
        }
        let mut current = self
            .resolved
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        for &name in names {
            current.remove(name);
        }
        current.extend(resolved);
    }

    async fn read(&self, name: &'static str) -> Option<String> {
        let Ok(slot) = Arc::clone(&self.slots).acquire_owned().await else {
            tracing::warn!(secret = name, "the region lookup pool is closed");
            return None;
        };
        let environment = self.secrets.environment.lock().await.clone();
        let lookup = Arc::clone(&self.secrets.lookup);
        // A timed-out blocking read still owns its slot until the manager returns.
        let job = self.tasks.spawn_blocking(move || {
            let result = lookup.get_secret_str(&environment, name, None);
            drop(slot);
            result
        });
        match job.await {
            Ok(Ok(value)) => return value.map(|text| text.expose_secret().to_owned()),
            Ok(Err(error)) => {
                tracing::warn!(%error, secret = name, "the AWS region could not be read");
            }
            Err(error) => {
                tracing::warn!(%error, secret = name, "the region lookup task failed");
            }
        }
        None
    }
}

impl EnvironmentLookup for LiveRegions {
    fn lookup(&self, name: &str) -> Option<String> {
        self.resolved
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(name)
            .cloned()
    }
}
