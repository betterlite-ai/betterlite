use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::time::Duration;

use betterlite_core::api::response_chat_dispatch::port::BridgeStream;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatMessage;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_openai::codestral_records::reply::CodestralReply;
use betterlite_openai::openai_base_config::Object;
use betterlite_vertex::endpoint_target::partner::Partner;
use betterlite_vertex::model_policy::error::VertexAiError;
use betterlite_vertex::partner_count::response::PartnerCount;
use betterlite_vertex::token_cache::CredentialCache;
use betterlite_vertex::token_cache::access_token_source::configured_credentials;
use betterlite_vertex::token_cache::probe::AccessToken;
use secrecy::SecretString;
use serde_json::Value;

use self::selection::{bearer_headers, select, stream_flag, strip_version, vertex_url};
use crate::operation::{ChatOperation, OperationError, OperationRequest, RequestKind};

mod selection;
mod tests;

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

#[derive(Debug, Clone)]
pub struct VertexPartnerInput {
    pub route: VertexPartnerRoute,
    pub model: String,
    pub messages: Vec<ChatMessage>,
    pub optional_params: Object,
    pub litellm_params: Object,
    // Keep deployment credentials raw until the completion boundary, where the shared cache resolves them once.
    pub vertex_credentials: Option<Json>,
    pub vertex_project: Option<String>,
    pub access_token: AccessToken,
    pub vertex_project: Option<String>,
    pub vertex_location: Option<String>,
    pub api_base: Option<String>,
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
    pub model: String,
    pub messages: Vec<ChatMessage>,
    pub optional_params: Object,
    pub url: String,
    pub access_token: SecretString,
    pub headers: BTreeMap<String, String>,
    pub timeout: Option<Duration>,
}

impl fmt::Debug for HandlerCall {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HandlerCall")
            .field("model", &self.model)
            .field("messages", &self.messages)
            .field("optional_params", &self.optional_params)
            .field("url", &self.url)
            .field("access_token", &"[REDACTED]")
            .field("headers", &self.headers.keys().collect::<Vec<_>>())
            .field("timeout", &self.timeout)
            .finish()
    }
}

// Gemma, Model Garden and count tokens form their own URLs from the deployment's api_base inside their leaves
#[derive(Debug, Clone)]
pub struct EndpointCall {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    pub optional_params: Object,
    pub api_base: Option<String>,
    pub access_token: AccessToken,
    pub headers: BTreeMap<String, String>,
    pub timeout: Option<Duration>,
}

pub enum VertexPartnerResult {
    Chat(Box<ChatResponse>),
    Text(Box<CodestralReply>),
    Stream(BridgeStream),
    Count(Box<PartnerCount>),
}

// LiteLLM's partner completion selects a partner before it forms the URL, and only then strips a versioned model
pub fn prepare(
    input: VertexPartnerInput,
    catalog: &ModelCatalog,
) -> Result<VertexPartnerPrepared, VertexAiError> {
    match input.route {
        VertexPartnerRoute::Partner => partner(input, catalog),
        VertexPartnerRoute::Gemma => Ok(VertexPartnerPrepared::Gemma(Box::new(endpoint(input)))),
        VertexPartnerRoute::ModelGarden => Ok(VertexPartnerPrepared::ModelGarden(Box::new(
            endpoint(input),
        ))),
        VertexPartnerRoute::CountTokens => Ok(VertexPartnerPrepared::CountTokens(Box::new(
            endpoint(input),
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
    catalog: &ModelCatalog,
) -> Result<VertexPartnerPrepared, VertexAiError> {
    let stream = stream_flag(&mut input.optional_params)?;
    let partner = select(input.model.as_str())?;
    let url = vertex_url(catalog, &input, partner, stream)?;
    // the URL keeps the versioned model; only the handler's body model loses the @ suffix
    let model = strip_version(input.model.as_str()).to_owned();
    // litellm_params.get("text_completion") is True compares with the boolean singleton, so only true turns the FIM path on
    let fim = model.contains("codestral")
        && matches!(
            input.litellm_params.get(TEXT_COMPLETION),
            Some(Value::Bool(true))
        );
    let claude = partner == Partner::Claude;
    let openai_like = partner == Partner::Llama;
    if fim {
        input
            .optional_params
            .insert(MODEL.to_owned(), Value::String(model.clone()));
    }
    if claude {
        input.optional_params.insert(
            ANTHROPIC_VERSION.to_owned(),
            Value::String(VERTEX_VERSION.to_owned()),
        );
        input
            .optional_params
            .insert(VERTEX_REQUEST.to_owned(), Value::Bool(true));
    }
    let headers = if claude {
        bearer_headers(&input.extra_headers, &input.access_token.token)
    } else {
        input.extra_headers
    };
    let call = Box::new(HandlerCall {
        model,
        messages: input.messages,
        optional_params: input.optional_params,
        url,
        access_token: input.access_token.token,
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

fn endpoint(input: VertexPartnerInput) -> EndpointCall {
    EndpointCall {
        model: input.model,
        messages: input.messages,
        optional_params: input.optional_params,
        api_base: input.api_base,
        access_token: input.access_token,
        headers: input.extra_headers,
        timeout: input.timeout,
    }
}

pub trait VertexPartnerHandlers {
    fn codestral_fim(
        &self,
        call: &HandlerCall,
    ) -> impl Future<Output = Result<VertexPartnerResult, VertexAiError>> + Send;

    fn claude(
        &self,
        call: &HandlerCall,
    ) -> impl Future<Output = Result<VertexPartnerResult, VertexAiError>> + Send;

    fn openai_like(
        &self,
        call: &HandlerCall,
    ) -> impl Future<Output = Result<VertexPartnerResult, VertexAiError>> + Send;

    fn compatible(
        &self,
        call: &HandlerCall,
    ) -> impl Future<Output = Result<VertexPartnerResult, VertexAiError>> + Send;

    fn gemma(
        &self,
        call: &EndpointCall,
    ) -> impl Future<Output = Result<VertexPartnerResult, VertexAiError>> + Send;

    fn model_garden(
        &self,
        call: &EndpointCall,
    ) -> impl Future<Output = Result<VertexPartnerResult, VertexAiError>> + Send;

    fn count_tokens(
        &self,
        call: &EndpointCall,
    ) -> impl Future<Output = Result<VertexPartnerResult, VertexAiError>> + Send;
}

pub async fn execute<Handlers>(
    prepared: &VertexPartnerPrepared,
    handlers: &Handlers,
) -> Result<VertexPartnerResult, VertexAiError>
where
    Handlers: VertexPartnerHandlers + Sync,
{
    match prepared {
        VertexPartnerPrepared::CodestralFim(call) => handlers.codestral_fim(call).await,
        VertexPartnerPrepared::Claude(call) => handlers.claude(call).await,
        VertexPartnerPrepared::OpenAiLike(call) => handlers.openai_like(call).await,
        VertexPartnerPrepared::Compatible(call) => handlers.compatible(call).await,
        VertexPartnerPrepared::Gemma(call) => handlers.gemma(call).await,
        VertexPartnerPrepared::ModelGarden(call) => handlers.model_garden(call).await,
        VertexPartnerPrepared::CountTokens(call) => handlers.count_tokens(call).await,
    }
}

// The public completion boundary mirrors VertexAIPartnerModels.completion: resolve credentials once,
// then perform partner selection and invoke the selected operation leaf.
pub async fn completion<Handlers>(
    mut input: VertexPartnerInput,
    catalog: &ModelCatalog,
    credentials: &CredentialCache,
    handlers: &Handlers,
) -> Result<VertexPartnerResult, VertexAiError>
where
    Handlers: VertexPartnerHandlers + Sync,
{
    let configured =
        configured_credentials(input.vertex_credentials.as_ref()).map_err(|error| {
            VertexAiError {
                status_code: 500,
                message: error.to_string(),
                headers: None,
            }
        })?;
    input.access_token = credentials
        .get_access_token(configured.as_ref(), input.vertex_project.as_deref())
        .await
        .map_err(|error| VertexAiError {
            status_code: 500,
            message: error.to_string(),
            headers: None,
        })?;
    let prepared = prepare(input, catalog)?;
    execute(&prepared, handlers).await
}
