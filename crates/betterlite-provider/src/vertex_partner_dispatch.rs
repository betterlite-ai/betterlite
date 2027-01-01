use betterlite_openai::text_completion_execution::http::headers::Headers as Protected;
use betterlite_vertex::token_cache::access_token_source::configured_credentials;
use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use betterlite_context::anthropic_catalog_lookup::candidates::CandidatePatterns;
use betterlite_core::api::response_chat_dispatch::port::BridgeStream;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use betterlite_models::source::CatalogSnapshot;
use betterlite_openai::chat::{ChatMessage, response::ChatResponse};
use betterlite_openai::codestral_records::reply::CodestralReply;
use betterlite_openai::openai_base_config::Object;
use betterlite_vertex::endpoint_target::partner::Partner;
use betterlite_vertex::model_policy::error::VertexAiError;
use betterlite_vertex::partner_count::response::PartnerCount;
use betterlite_vertex::token_cache::CredentialCache;
use betterlite_vertex::token_cache::probe::AccessToken;
use secrecy::SecretString;

use self::error::{VertexPartnerCompletionError, VertexPartnerPrepareError};
use self::selection::{
    bearer_headers, select, stream_flag, strip_version, vertex_url, write_flags,
};
use crate::anthropic_dispatch::gateway::runtime::CapabilityCatalogs;
use crate::operation::{ChatOperation, OperationError, OperationRequest, RequestKind};

pub(crate) mod claude;
mod compatible;
mod count;
mod entry;
pub mod error;
mod fim;
mod gemma;
mod handlers;
mod http;
mod logging;
mod selection;
mod tests;
use entry::execute;

pub async fn completion(
    input: VertexPartnerInput,
    snapshot: Arc<CatalogSnapshot>,
    handlers: &ProductionHandlers,
    client: &ProxiedClient,
) -> Result<VertexPartnerResult, VertexPartnerCompletionError> {
    let configured = configured_credentials(input.vertex_credentials.as_ref())?;
    let access_token = handlers
        .credentials
        .get_access_token(configured.as_ref(), input.vertex_project.as_deref())
        .await?;
    let prepared = prepare_with_token(input, access_token, snapshot)?;
    Ok(execute(&prepared, handlers, client).await?)
}

const PROVIDER: &str = "vertex_ai";
const MODEL: &str = "model";
const STREAM: &str = "stream";
const TEXT_COMPLETION: &str = "text_completion";
const ANTHROPIC_VERSION: &str = "anthropic_version";
const VERTEX_REQUEST: &str = "is_vertex_request";
const VERTEX_VERSION: &str = "vertex-2023-10-16";

// the framework's OperationRequest tests build this variant from its bare name, so it stays a unit; the call's data is VertexPartnerInput
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VertexPartnerRequest;

// _complete_vertex_ai picks the route from the model before any partner handler runs; B1306's predicates own that choice
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VertexPartnerRoute {
    Partner,
    Gemma,
    ModelGarden,
    CountTokens,
}

#[derive(Clone)]
pub struct VertexPartnerInput {
    pub route: VertexPartnerRoute,
    pub model: String,
    pub messages: Vec<ChatMessage>,
    pub optional_params: Object,
    pub litellm_params: Object,
    // Keep deployment credentials raw until the completion boundary, where the shared cache resolves them once.
    pub vertex_credentials: Option<Json>,
    pub vertex_project: Option<String>,
    pub vertex_location: Option<String>,
    pub api_base: Option<String>,
    pub text_headers: Protected,
    pub extra_headers: BTreeMap<String, String>,
    pub timeout: Option<Duration>,
}

#[derive(Debug, Clone)]
pub enum VertexPartnerPrepared {
    CodestralFim(Box<HandlerCall>),
    Claude(Box<HandlerCall>),
    OpenAiLike(Box<HandlerCall>),
    Compatible(Box<HandlerCall>),
    Gemma(Box<EndpointCall>),
    ModelGarden(Box<EndpointCall>),
    CountTokens(Box<EndpointCall>),
}

// the arguments the four partner handlers receive after selection, URL formation and the per-arm writes
#[derive(Clone)]
pub struct HandlerCall {
    pub snapshot: Arc<CatalogSnapshot>,
    pub litellm_params: Object,
    pub model: String,
    pub messages: Vec<ChatMessage>,
    pub optional_params: Object,
    pub url: String,
    pub access_token: SecretString,
    pub text_headers: Protected,
    pub headers: BTreeMap<String, String>,
    pub timeout: Option<Duration>,
}

impl fmt::Debug for HandlerCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HandlerCall")
            .field("model", &self.model)
            .field("messages", &self.messages)
            .field("optional_params", &self.optional_params)
            .field("url", &self.url)
            .field("access_token", &"[REDACTED]")
            .field("headers", &self.headers.keys().collect::<Vec<_>>())
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

// Gemma, Model Garden and count tokens form their own URLs from the deployment's api_base inside their leaves
#[derive(Debug, Clone)]
pub struct EndpointCall {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    pub optional_params: Object,
    pub api_base: Option<String>,
    pub vertex_project: Option<String>,
    pub vertex_location: Option<String>,
    pub access_token: AccessToken,
    pub timeout: Option<Duration>,
}

pub enum VertexPartnerResult {
    Chat(Box<ChatResponse>),
    Text(Box<CodestralReply>),
    Stream(BridgeStream),
    Count(Box<PartnerCount>),
}

pub struct ProductionHandlers {
    pub patterns: CandidatePatterns,
    pub catalogs: Arc<CapabilityCatalogs>,
    pub credentials: CredentialCache,
}

// LiteLLM's partner completion selects a partner before it forms the URL, and only then strips a versioned model
fn prepare_with_token(
    input: VertexPartnerInput,
    access_token: AccessToken,
    snapshot: Arc<CatalogSnapshot>,
) -> Result<VertexPartnerPrepared, VertexPartnerPrepareError> {
    match input.route {
        VertexPartnerRoute::Partner => partner(input, access_token, snapshot),
        VertexPartnerRoute::Gemma => Ok(VertexPartnerPrepared::Gemma(Box::new(endpoint(
            input,
            access_token,
        )))),
        VertexPartnerRoute::ModelGarden => Ok(VertexPartnerPrepared::ModelGarden(Box::new(
            endpoint(input, access_token),
        ))),
        VertexPartnerRoute::CountTokens => Ok(VertexPartnerPrepared::CountTokens(Box::new(
            endpoint(input, access_token),
        ))),
    }
}

// Only chat and stream operations reach the partner handlers; the closed contract rejects the rest by name.
pub fn chat_operation(operation: &OperationRequest) -> Result<&ChatOperation, OperationError> {
    match operation.kind() {
        RequestKind::Chat(chat) | RequestKind::Stream(chat) => Ok(chat),
        RequestKind::Embedding(_) => Err(OperationError::UnsupportedOperation {
            provider: String::from(PROVIDER),
            operation: String::from("embedding"),
        }),
        RequestKind::Other => Err(OperationError::UnsupportedOperation {
            provider: String::from(PROVIDER),
            operation: String::from("provider endpoint"),
        }),
    }
}

fn partner(
    mut input: VertexPartnerInput,
    access_token: AccessToken,
    snapshot: Arc<CatalogSnapshot>,
) -> Result<VertexPartnerPrepared, VertexPartnerPrepareError> {
    let stream =
        stream_flag(&mut input.optional_params).map_err(VertexPartnerPrepareError::Flag)?;
    let partner = select(input.model.as_str()).map_err(VertexPartnerPrepareError::Model)?;
    let url = vertex_url(&snapshot.catalog, &input, &access_token, partner, stream)
        .map_err(VertexPartnerPrepareError::Target)?;
    // the URL keeps the versioned model; only the handler's body model loses the @ suffix
    let model = strip_version(input.model.as_str()).to_owned();
    // litellm_params.get("text_completion") is True compares with the boolean singleton, so only true turns the FIM path on
    let fim = model.contains("codestral")
        && input.litellm_params.get(TEXT_COMPLETION) == Some(&serde_json::json!(true));
    let claude = partner == Partner::Claude;
    let openai_like = partner == Partner::Llama;
    write_flags(&mut input.optional_params, &model, partner, fim);
    let headers = if claude {
        bearer_headers(&input.extra_headers, &access_token.token)
    } else {
        input.extra_headers
    };
    let call = Box::new(HandlerCall {
        snapshot,
        litellm_params: input.litellm_params,
        model,
        messages: input.messages,
        optional_params: input.optional_params,
        url,
        access_token: access_token.token,
        text_headers: input.text_headers,
        headers,
        timeout: input.timeout,
    });
    if fim {
        return Ok(VertexPartnerPrepared::CodestralFim(call));
    }
    if claude {
        return Ok(VertexPartnerPrepared::Claude(call));
    }
    if openai_like {
        return Ok(VertexPartnerPrepared::OpenAiLike(call));
    }
    Ok(VertexPartnerPrepared::Compatible(call))
}

fn endpoint(input: VertexPartnerInput, access_token: AccessToken) -> EndpointCall {
    EndpointCall {
        model: input.model,
        messages: input.messages,
        optional_params: input.optional_params,
        api_base: input.api_base,
        vertex_project: input.vertex_project,
        vertex_location: input.vertex_location,
        access_token,
        timeout: input.timeout,
    }
}

pub trait VertexPartnerHandlers {
    fn codestral_fim(
        &self,
        client: &ProxiedClient,
        call: &HandlerCall,
    ) -> impl Future<Output = Result<VertexPartnerResult, VertexAiError>> + Send;

    fn claude(
        &self,
        client: &ProxiedClient,
        call: &HandlerCall,
    ) -> impl Future<Output = Result<VertexPartnerResult, VertexAiError>> + Send;

    fn openai_like(
        &self,
        client: &ProxiedClient,
        call: &HandlerCall,
    ) -> impl Future<Output = Result<VertexPartnerResult, VertexAiError>> + Send;

    fn compatible(
        &self,
        client: &ProxiedClient,
        call: &HandlerCall,
    ) -> impl Future<Output = Result<VertexPartnerResult, VertexAiError>> + Send;

    fn gemma(
        &self,
        client: &ProxiedClient,
        call: &EndpointCall,
    ) -> impl Future<Output = Result<VertexPartnerResult, VertexAiError>> + Send;

    fn model_garden(
        &self,
        client: &ProxiedClient,
        call: &EndpointCall,
    ) -> impl Future<Output = Result<VertexPartnerResult, VertexAiError>> + Send;

    fn count_tokens(
        &self,
        client: &ProxiedClient,
        call: &EndpointCall,
    ) -> impl Future<Output = Result<VertexPartnerResult, VertexAiError>> + Send;
}
