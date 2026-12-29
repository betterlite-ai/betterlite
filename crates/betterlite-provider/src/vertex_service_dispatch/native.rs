use std::time::Duration;

use super::files::Storage;
use betterlite_config::sections::studio_identity::Settings as StudioSettings;
use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_config::sections::vertex_credential_sources::credential_source::{
    ConfiguredCredentials, CredentialDecodeError,
};
use betterlite_config::sections::vertex_schema_shaping::Settings;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody, text_headers};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::catalog::ModelCatalog;
use betterlite_vertex::cache_lookup::transport::CacheTransport;
use betterlite_vertex::credential_sources::getters::VertexParams;
use betterlite_vertex::google_count_tokens::error::GoogleCountError;
use betterlite_vertex::google_count_tokens::transport::header_map;
use betterlite_vertex::google_native_content::auth::{NativeAuth, auth_token_and_url};
use betterlite_vertex::google_native_content::capabilities::NativeProvider;
use betterlite_vertex::google_native_content::error::NativeContentError;
use betterlite_vertex::google_native_content::request::{
    GenerateContentRequest, transform_request,
};
use betterlite_vertex::google_native_content::response::{RawResponse, transform_response};
use betterlite_vertex::studio_identity::NativeParams;
use betterlite_vertex::vertex_agent_engine::error::AgentEngineError;
use betterlite_vertex::vertex_agent_engine::records::{
    AgentEngineTarget, SUPPORTED_OPENAI_PARAMS, complete_url,
};
use betterlite_vertex::vertex_batch_create::fetch::ProtectedGet;
use betterlite_vertex::vertex_batch_lifecycle::error::VertexBatchLifecycleError;
use betterlite_vertex::vertex_files::error::VertexFilesError;
use betterlite_vertex::vertex_rag_ingest::error::RagIngestError;
use betterlite_vertex::vertex_rag_ingest::execution::{RagIngest, StoreRequest};
use http::Method;
use std::sync::Arc;
use thiserror::Error;

use super::batches::run_batch;
use super::files::{FileOperation, run_file};
use super::{BatchOperation, Services, VertexServicePrepared, VertexServiceResult as Reply};
use crate::operation::{OperationError, OperationRequest, OperationResult, success};
use crate::prepared::PreparedRequest;

pub struct AgentConfig {
    pub url: String,
    pub supported: &'static [&'static str],
}

pub enum ServiceOperation<'call> {
    File(FileOperation<'call>, Duration),
    Batch(BatchOperation<'call>, Option<Duration>),
    AgentEngine(&'call str),
    Ingest(&'call dyn RagIngest, StoreRequest<'call>),
    Generate(Generation<'call>),
}

pub struct Generation<'call> {
    pub request: &'call GenerateContentRequest,
    pub schema: &'call Settings,
    pub catalog: &'call ModelCatalog,
    pub deadline: Duration,
}

#[derive(Debug, Error)]
pub enum NativeError {
    #[error("a native Vertex service needs a Vertex service request and deployment")]
    Unsupported,
    #[error(transparent)]
    Credentials(#[from] CredentialDecodeError),
    #[error(transparent)]
    Batch(#[from] VertexBatchLifecycleError),
    #[error(transparent)]
    File(#[from] VertexFilesError),
    #[error(transparent)]
    Agent(#[from] AgentEngineError),
    #[error(transparent)]
    Ingestion(#[from] RagIngestError),
    #[error(transparent)]
    Content(#[from] NativeContentError),
    #[error(transparent)]
    Headers(#[from] GoogleCountError),
    #[error(transparent)]
    Operation(#[from] OperationError),
    #[error("the Vertex request URL is invalid")]
    Url(#[from] url::ParseError),
    #[error("the Vertex request cannot be encoded")]
    Encode(#[from] serde_json::Error),
    #[error("the Vertex request failed")]
    Transport(#[from] TransportError),
}

impl VertexServicePrepared {
    #[must_use]
    pub fn params(&self) -> VertexParams<'_> {
        VertexParams {
            credentials: self.credentials.as_deref(),
            project: self.project.as_deref(),
            location: self.location.as_deref(),
            ai_credentials: None,
            ai_project: None,
            ai_location: None,
        }
    }
}

impl<Transport: CacheTransport, Fetch: ProtectedGet> Services<'_, Transport, Fetch> {
    pub async fn execute(
        &self,
        request: &OperationRequest,
        prepared: &PreparedRequest,
        operation: ServiceOperation<'_>,
    ) -> Result<OperationResult, NativeError> {
        let (OperationRequest::VertexService(_), PreparedRequest::VertexService(deployment)) =
            (request, prepared)
        else {
            return Err(NativeError::Unsupported);
        };
        let result = match operation {
            ServiceOperation::File(file, deadline) => {
                run_file(deployment, file, deadline, self).await?
            }
            ServiceOperation::Batch(batch, timeout) => {
                run_batch(deployment, batch, timeout, self).await?
            }
            ServiceOperation::AgentEngine(model) => {
                let target = AgentEngineTarget {
                    model,
                    project: deployment.project.as_deref(),
                    location: deployment.location.as_deref(),
                };
                Reply::AgentEngine(AgentConfig {
                    url: complete_url(&target)?,
                    supported: &SUPPORTED_OPENAI_PARAMS,
                })
            }
            ServiceOperation::Ingest(provider, upload) => {
                Reply::Ingested(provider.store(upload).await?)
            }
            ServiceOperation::Generate(content) => self.generate(deployment, content).await?,
        };
        Ok(OperationResult::VertexService(result))
    }

    async fn generate(
        &self,
        deployment: &VertexServicePrepared,
        generation: Generation<'_>,
    ) -> Result<Reply, NativeError> {
        let params = deployment.params();
        let auth = NativeAuth {
            provider: NativeProvider::Vertex,
            model: &generation.request.model,
            api_base: deployment.api_base.as_deref(),
            stream: false,
            params,
            vertex: &VertexSettings::default(),
            studio: &StudioSettings::default(),
            studio_keys: NativeParams::default(),
        };
        let target = auth_token_and_url(generation.catalog, &auth, |_, _| {
            self.credentials
                .get_access_token(params.credentials, params.project)
        })
        .await?;
        let body = transform_request(auth.provider, generation.request, generation.schema)?;
        let outbound = OutboundRequest {
            method: Method::POST,
            url: target.url.parse()?,
            query: Vec::new(),
            headers: header_map(&target.headers)?,
            body: RequestBody::Json(serde_json::to_vec(&body)?),
            deadline: generation.deadline,
        };
        let response = success(self.transport.send(outbound).await?)?;
        let generated = transform_response(&RawResponse {
            status: response.status,
            headers: &text_headers(&response.headers),
            body: &response.body,
        })?;
        Ok(Reply::Generated(Box::new(generated)))
    }
}

impl NativeError {
    #[must_use]
    pub fn status(&self) -> u16 {
        use NativeError::{
            Agent, Content, Credentials, Encode, Headers, Ingestion, Operation, Transport,
            Unsupported, Url,
        };
        match self {
            Self::Batch(error) => error.status_code(),
            Self::File(error) => error.status_code().unwrap_or(500),
            Self::Operation(OperationError::Provider { response }) => response.status,
            Credentials(_) | Agent(_) | Ingestion(_) | Content(_) | Headers(_) | Operation(_)
            | Url(_) | Encode(_) | Transport(_) | Unsupported => 500,
        }
    }
}

impl VertexServicePrepared {
    pub fn resolved(
        api_base: Option<String>,
        project: Option<String>,
        location: Option<String>,
        account: Option<String>,
    ) -> Result<Self, NativeError> {
        let credentials = account
            .map(ConfiguredCredentials::from_text)
            .transpose()?
            .map(Arc::new);
        Ok(Self {
            api_base,
            project,
            location,
            credentials,
            custom_endpoint: false,
            storage: Storage::default(),
        })
    }

    pub fn configured<Field: Fn(&str) -> Option<String>>(
        settings: &VertexSettings,
        base: Option<String>,
        field: Field,
    ) -> Result<Self, NativeError> {
        let mut deployment = Self::resolved(
            base,
            field("vertex_project").or_else(|| settings.project.clone()),
            field("vertex_location").or_else(|| settings.location.clone()),
            field("vertex_credentials"),
        )?;
        deployment.credentials = deployment
            .credentials
            .or_else(|| settings.credentials.clone().map(Arc::new));
        deployment.custom_endpoint = field("custom_endpoint").as_deref() == Some("true");
        Ok(deployment)
    }
}
