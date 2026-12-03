use std::collections::BTreeMap;
use std::fmt;
use std::future::{Future, ready};
use std::sync::Mutex;
use std::time::Duration;

use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_core::api::chat_response_stream::source::AsyncChunkStream;
use betterlite_core::api::messages_stream_split::errors::StreamFailure;
use betterlite_core::api::response_chat_dispatch::port::BridgeStream;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, LogRecord, LogSink, PrePostEnv,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatMessage;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_openai::codestral_records::reply::CodestralReply;
use betterlite_openai::compatible_line_stream::Mode;
use betterlite_openai::openai_base_config::Object;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_vertex::credential_sources::getters::VertexParams;
use betterlite_vertex::endpoint_target::partner::Partner;
use betterlite_vertex::gemma_call::error::FailureStatus;
use betterlite_vertex::gemma_call::execute as gemma_execute;
use betterlite_vertex::gemma_call::plan::{GemmaCall, Invocation};
use betterlite_vertex::gemma_envelope::post::{
    GemmaPost, PostFuture, PostReply, PostRequest, Timeout,
};
use betterlite_vertex::gemma_envelope::response::{GemmaReply, SingleResponseStreamFactory};
use betterlite_vertex::model_policy::error::VertexAiError;
use betterlite_vertex::partner_count::call::{PartnerCountOverrides, PartnerCountRequest};
use betterlite_vertex::partner_count::options::PartnerCountOptions;
use betterlite_vertex::partner_count::response::PartnerCount;
use betterlite_vertex::token_cache::CredentialCache;
use betterlite_vertex::token_cache::access_token_source::configured_credentials;
use betterlite_vertex::token_cache::probe::AccessToken;
use betterlite_vertex::vertex_interactions::mint::{MintAccessToken, MintFuture};
use futures_util::StreamExt as _;
use http::{HeaderMap, HeaderName, HeaderValue, Method};
use secrecy::SecretString;
use serde_json::Value;
use uuid::Uuid;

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
    pub vertex_project: Option<String>,
    pub vertex_location: Option<String>,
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

pub struct ProductionHandlers {
    pub client: ProxiedClient,
    pub credentials: CredentialCache,
}

// LiteLLM's partner completion selects a partner before it forms the URL, and only then strips a versioned model
fn prepare_with_token(
    input: VertexPartnerInput,
    access_token: AccessToken,
    catalog: &ModelCatalog,
) -> Result<VertexPartnerPrepared, VertexAiError> {
    match input.route {
        VertexPartnerRoute::Partner => partner(input, access_token, catalog),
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
    catalog: &ModelCatalog,
) -> Result<VertexPartnerPrepared, VertexAiError> {
    let stream = stream_flag(&mut input.optional_params)?;
    let partner = select(input.model.as_str())?;
    let url = vertex_url(catalog, &input, &access_token, partner, stream)?;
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
        bearer_headers(&input.extra_headers, &access_token.token)
    } else {
        input.extra_headers
    };
    let call = Box::new(HandlerCall {
        model,
        messages: input.messages,
        optional_params: input.optional_params,
        url,
        access_token: access_token.token,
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

impl VertexPartnerHandlers for ProductionHandlers {
    async fn codestral_fim(
        &self,
        call: &HandlerCall,
    ) -> Result<VertexPartnerResult, VertexAiError> {
        use betterlite_openai::codestral_call::execute::CodestralCall;
        use betterlite_openai::codestral_call::log::{
            CallLogger, PostCallLogger, PreCall, StreamPostCall,
        };
        use betterlite_openai::codestral_call::plan::{CodestralRequest, Mode, prepare};
        use betterlite_openai::codestral_records::RecordSource;
        use betterlite_openai::codestral_records::options::CodestralSettings;
        use betterlite_prompts::factory::PromptFactory;
        use betterlite_prompts::factory::hub::{Hub, builtin_entries};

        #[derive(Default)]
        struct Discard;
        impl PostCallLogger for Discard {
            fn post_call(
                &mut self,
                _call: betterlite_openai::codestral_records::reply::PostCall<'_>,
            ) {
            }
        }
        impl CallLogger for Discard {
            fn pre_call(&mut self, _call: PreCall<'_>) {}
            fn stream_post_call(&mut self, _call: StreamPostCall<'_>) {}
        }

        let messages =
            serde_json::from_value(serde_json::to_value(&call.messages).map_err(internal_error)?)
                .map_err(internal_error)?;
        let prompts = PromptFactory {
            cache: Mutex::new(builtin_entries()),
            hub: Hub::Unreachable,
        };
        let settings = CodestralSettings::default();
        let headers = call.headers.clone();
        let request = CodestralRequest {
            api_key: Some(&call.access_token),
            headers: &headers,
            model: &call.model,
            messages: &messages,
            api_base: Some(&call.url),
            custom_prompts: &BTreeMap::new(),
            optional_params: &call.optional_params,
            settings: &settings,
            mode: Mode::Async,
            timeout: call.timeout.unwrap_or(self.client.limits.read_timeout),
        };
        let mut logger = Discard;
        let plan = prepare(&request, &prompts, chrono::Utc::now(), &mut logger)
            .await
            .map_err(internal_error)?;
        let source = RecordSource {
            id: Uuid::new_v4(),
            created: betterlite_openai::compatible_wire::system_clock(),
        };
        let reply = CodestralCall {
            client: self.client.clone(),
        }
        .complete(&plan, source, &mut logger)
        .await
        .map_err(|error| VertexAiError {
            status_code: error.status_code().unwrap_or(500),
            message: error.to_string(),
            headers: None,
        })?;
        Ok(VertexPartnerResult::Text(Box::new(reply)))
    }

    async fn claude(&self, call: &HandlerCall) -> Result<VertexPartnerResult, VertexAiError> {
        post_claude(
            &self.client,
            &call.optional_params,
            &call.messages,
            &call.url,
            &call.access_token,
            &call.headers,
            call.timeout,
        )
        .await
    }

    async fn openai_like(&self, call: &HandlerCall) -> Result<VertexPartnerResult, VertexAiError> {
        llama3_response(&self.client, call).await
    }

    async fn compatible(&self, call: &HandlerCall) -> Result<VertexPartnerResult, VertexAiError> {
        compatible_chat(
            &self.client,
            &call.messages,
            &call.optional_params,
            &call.model,
            &call.url,
            &call.access_token,
            &call.headers,
            call.timeout,
            true,
        )
        .await
    }

    async fn gemma(&self, call: &EndpointCall) -> Result<VertexPartnerResult, VertexAiError> {
        let mut optional_params = call.optional_params.clone();
        let stream = stream_flag(&mut optional_params)?;
        let optional_params =
            serde_json::from_value(Value::Object(optional_params)).map_err(internal_error)?;
        let gemma_call = GemmaCall {
            model: &call.model,
            messages: &call.messages,
            optional_params: &optional_params,
            api_base: call.api_base.as_deref(),
            credentials: &call.access_token,
            stream,
            invocation: Invocation::Async,
            timeout: call.timeout,
            identifier: Uuid::new_v4,
            clock: betterlite_openai::compatible_wire::system_clock,
        };
        let transport = GemmaProxy(&self.client);
        let factory = GemmaFactory;
        match gemma_execute::completion(&gemma_call, None, &transport, &factory)
            .await
            .map_err(|error| VertexAiError {
                status_code: error.status_code(),
                message: error.to_string(),
                headers: None,
            })? {
            GemmaReply::Response(response) => Ok(VertexPartnerResult::Chat(response)),
            GemmaReply::Stream(Ok(stream)) => Ok(VertexPartnerResult::Stream(stream)),
            GemmaReply::Stream(Err(error)) => Err(internal_error(error)),
        }
    }

    async fn model_garden(
        &self,
        call: &EndpointCall,
    ) -> Result<VertexPartnerResult, VertexAiError> {
        let target = betterlite_vertex::model_garden::model_garden_target(
            &betterlite_vertex::model_garden::ModelGardenTargetInput {
                model: &call.model,
                api_base: call.api_base.as_deref(),
                vertex_location: call.vertex_location.as_deref(),
                vertex_project: call.vertex_project.as_deref(),
                resolved_project: &call.access_token.project,
            },
        )
        .map_err(internal_error)?;
        compatible_chat(
            &self.client,
            &call.messages,
            &call.optional_params,
            &target.model,
            &target.api_base,
            &call.access_token.token,
            &call.headers,
            call.timeout,
            false,
        )
        .await
    }

    async fn count_tokens(
        &self,
        call: &EndpointCall,
    ) -> Result<VertexPartnerResult, VertexAiError> {
        let messages = serde_json::to_value(&call.messages).map_err(internal_error)?;
        let messages = serde_json::from_value(messages).map_err(internal_error)?;
        let settings = VertexSettings::default();
        let options = serde_json::from_value(Value::Object(call.optional_params.clone()))
            .map_err(internal_error)?;
        let request = PartnerCountRequest {
            model: &call.model,
            messages: &messages,
            params: VertexParams {
                project: call.vertex_project.as_deref(),
                location: call.vertex_location.as_deref(),
                ..VertexParams::default()
            },
            options: &options,
            settings: &settings,
            api_base: call.api_base.as_deref(),
            overrides: PartnerCountOverrides {
                project: call.vertex_project.as_deref(),
                location: call.vertex_location.as_deref(),
                credentials: None,
            },
        };
        let mint = ResolvedMint(call.access_token.clone());
        let result =
            betterlite_vertex::partner_count::call::count_tokens(&self.client, &request, &mint)
                .await?;
        Ok(VertexPartnerResult::Count(Box::new(result)))
    }
}

struct ResolvedMint(AccessToken);

impl MintAccessToken for ResolvedMint {
    fn mint<'mint>(
        &'mint self,
        _credentials: Option<&'mint betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials>,
        _project: Option<&'mint str>,
    ) -> MintFuture<'mint> {
        Box::pin(ready(Ok(self.0.clone())))
    }
}

struct GemmaProxy<'client>(&'client ProxiedClient);

#[derive(Debug, thiserror::Error)]
enum GemmaPostFailure {
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error(transparent)]
    Url(#[from] url::ParseError),
    #[error(transparent)]
    HeaderName(#[from] http::header::InvalidHeaderName),
    #[error(transparent)]
    HeaderValue(#[from] http::header::InvalidHeaderValue),
}

impl FailureStatus for GemmaPostFailure {
    fn status_code(&self) -> Option<u16> {
        match self {
            Self::Transport(TransportError::Deadline(_) | TransportError::ConnectTimeout(_)) => {
                Some(408)
            }
            Self::Transport(_) | Self::Url(_) | Self::HeaderName(_) | Self::HeaderValue(_) => None,
        }
    }
}

impl GemmaPost for GemmaProxy<'_> {
    type Failure = GemmaPostFailure;

    fn post<'request>(
        &'request self,
        request: PostRequest<'request>,
        timeout: Timeout,
    ) -> PostFuture<'request, Self::Failure> {
        Box::pin(async move {
            let url = url::Url::parse(request.url)?;
            let mut headers = HeaderMap::new();
            for (name, value) in request.headers {
                headers.insert(
                    HeaderName::try_from(name.as_str())?,
                    HeaderValue::try_from(value.as_str())?,
                );
            }
            let deadline = match timeout {
                Timeout::Explicit(Some(deadline)) => deadline,
                Timeout::Explicit(None) | Timeout::ClientDefault => self.0.limits.read_timeout,
            };
            let response = self
                .0
                .send_following(OutboundRequest {
                    method: Method::POST,
                    url,
                    query: Vec::new(),
                    headers,
                    body: RequestBody::Json(request.body.to_vec()),
                    deadline,
                })
                .await?
                .buffered(self.0.limits.body_bytes)
                .await?;
            Ok(PostReply {
                status: response.status,
                body: response.body,
            })
        })
    }
}

struct GemmaFactory;

impl SingleResponseStreamFactory for GemmaFactory {
    type Stream =
        Result<BridgeStream, betterlite_core::api::vertex_partner_bindings::GemmaStreamError>;

    fn wrap_single_response(&self, response: &ChatResponse) -> Self::Stream {
        betterlite_core::api::vertex_partner_bindings::gemma_stream_factory(
            response,
            PROVIDER,
            &response.model,
            Default::default(),
        )
    }
}

async fn post_chat(
    client: &ProxiedClient,
    url: &str,
    model: &str,
    messages: &[ChatMessage],
    options: &Object,
    token: &SecretString,
    headers: &BTreeMap<String, String>,
    timeout: Option<Duration>,
) -> Result<VertexPartnerResult, VertexAiError> {
    let messages = serde_json::to_value(messages).map_err(internal_error)?;
    let mut body = Object::from_iter([
        (String::from("model"), Value::String(model.to_owned())),
        (String::from("messages"), messages),
    ]);
    body.extend(
        options
            .iter()
            .map(|(key, value)| (key.clone(), value.clone())),
    );
    send_json(client, url, Value::Object(body), token, headers, timeout).await
}

async fn post_claude(
    client: &ProxiedClient,
    options: &Object,
    messages: &[ChatMessage],
    url: &str,
    token: &SecretString,
    headers: &BTreeMap<String, String>,
    timeout: Option<Duration>,
) -> Result<VertexPartnerResult, VertexAiError> {
    let messages = serde_json::to_value(messages).map_err(internal_error)?;
    let mut body = options.clone();
    body.shift_remove(MODEL);
    body.insert(String::from("messages"), messages);
    send_json(client, url, Value::Object(body), token, headers, timeout).await
}

async fn compatible_chat(
    client: &ProxiedClient,
    messages: &[ChatMessage],
    options: &Object,
    model: &str,
    api_base: &str,
    token: &SecretString,
    headers: &BTreeMap<String, String>,
    timeout: Option<Duration>,
    custom_endpoint: bool,
) -> Result<VertexPartnerResult, VertexAiError> {
    let optional_params =
        serde_json::from_value(Value::Object(options.clone())).map_err(internal_error)?;
    let identifier = serde_json::to_value(messages).map_err(internal_error)?;
    let messages = serde_json::from_value(identifier).map_err(internal_error)?;
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).map_err(internal_error)?;
    let init = serde_json::from_value::<LoggingInit>(serde_json::json!({
        "model": model,
        "call_type": "completion",
        "start_time": "2026-01-01T00:00:00+00:00",
        "litellm_call_id": "vertex-partner",
        "function_id": "vertex-partner",
        "litellm_trace_id": "vertex-partner"
    }))
    .map_err(internal_error)?;
    let mut correlation = CorrelationContext::default();
    let mut logging = LoggingState::new(
        init,
        CorrelationSetup {
            context: &mut correlation,
            settings: CorrelationSettings::default(),
        },
        &redactor,
        || String::from("vertex-partner"),
        Duration::default,
    )
    .map_err(internal_error)?;
    let sink = DiscardLog;
    let env = PrePostEnv {
        debug: DebugSettings::default(),
        globals: GlobalFlags::default(),
        decision: Decision {
            content: false,
            key_info: false,
        },
        redactor: &redactor,
        log: &sink,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now: chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:05+00:00")
            .map_err(internal_error)?,
    };
    let execution = crate::compatible_chat_call::execution::CompatibleChatExecution {
        model,
        messages: &messages,
        custom_llm_provider: PROVIDER,
        api_base: Some(api_base),
        api_key: Some(token),
        headers: Some(headers),
        optional_params: &optional_params,
        custom_endpoint,
        timeout,
        mode: Mode::Async,
        fake_stream: false,
        transform_messages: None,
        streaming_decoder: None,
        identifier: Uuid::new_v4,
        clock: betterlite_openai::compatible_wire::system_clock,
    };
    match execution
        .execute(client, &mut logging, &env)
        .await
        .map_err(internal_error)?
    {
        crate::compatible_chat_call::send::CompatibleChatOutcome::Reply(reply) => {
            Ok(VertexPartnerResult::Chat(Box::new(reply.response)))
        }
        crate::compatible_chat_call::send::CompatibleChatOutcome::Stream(stream) => {
            Ok(VertexPartnerResult::Stream(BridgeStream::Wire(Box::new(
                CompatibleStreamBridge(*stream),
            ))))
        }
    }
}

struct DiscardLog;

impl LogSink for DiscardLog {
    fn emit(&self, _record: LogRecord) {}
}

struct CompatibleStreamBridge(crate::compatible_chat_call::stream::CompatibleChatStream);

#[async_trait::async_trait]
impl AsyncChunkStream for CompatibleStreamBridge {
    async fn next_chunk(&mut self) -> Result<Option<Json>, StreamFailure> {
        match &mut self.0 {
            crate::compatible_chat_call::stream::CompatibleChatStream::Lines(stream) => {
                match stream.next().await {
                    None => Ok(None),
                    Some(Err(error)) => Err(stream_failure(error)),
                    Some(Ok(chunk)) => stream_json(chunk).map(Some),
                }
            }
            crate::compatible_chat_call::stream::CompatibleChatStream::Fake(stream) => {
                match stream.next().await {
                    None => Ok(None),
                    Some(Err(error)) => Err(stream_failure(error)),
                    Some(Ok(chunk)) => stream_json(chunk).map(Some),
                }
            }
            crate::compatible_chat_call::stream::CompatibleChatStream::Decoder(stream) => {
                match stream.next().await {
                    None => Ok(None),
                    Some(Err(error)) => Err(stream_failure(error)),
                    Some(Ok(chunk)) => stream_json(chunk).map(Some),
                }
            }
        }
    }
}

fn stream_json<Chunk>(chunk: Chunk) -> Result<Json, StreamFailure>
where
    Chunk: serde::Serialize,
{
    let value = serde_json::to_value(chunk).map_err(stream_failure)?;
    serde_json::from_value(value).map_err(stream_failure)
}

fn stream_failure(error: impl fmt::Display) -> StreamFailure {
    StreamFailure::Unclassified {
        text: error.to_string(),
    }
}

async fn send_json(
    client: &ProxiedClient,
    url: &str,
    body: Value,
    token: &SecretString,
    headers: &BTreeMap<String, String>,
    timeout: Option<Duration>,
) -> Result<VertexPartnerResult, VertexAiError> {
    let response = send_raw(client, url, body, token, headers, timeout).await?;
    if !(200..300).contains(&response.status) {
        let headers = response
            .headers
            .iter()
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|value| (name.to_string(), value.to_owned()))
            })
            .collect();
        return Err(VertexAiError {
            status_code: response.status,
            message: String::from_utf8_lossy(&response.body).into_owned(),
            headers: Some(headers),
        });
    }
    let response = serde_json::from_slice(&response.body).map_err(internal_error)?;
    Ok(VertexPartnerResult::Chat(Box::new(response)))
}

async fn send_raw(
    client: &ProxiedClient,
    url: &str,
    body: Value,
    token: &SecretString,
    headers: &BTreeMap<String, String>,
    timeout: Option<Duration>,
) -> Result<betterlite_http::proxy::UpstreamResponse, VertexAiError> {
    let url = url::Url::parse(url).map_err(internal_error)?;
    let body = serde_json::to_vec(&body).map_err(internal_error)?;
    let mut header_map = HeaderMap::new();
    header_map.insert(
        HeaderName::from_static("authorization"),
        HeaderValue::try_from(format!(
            "Bearer {}",
            secrecy::ExposeSecret::expose_secret(token)
        ))
        .map_err(internal_error)?,
    );
    for (name, value) in headers {
        header_map.insert(
            HeaderName::try_from(name.as_str()).map_err(internal_error)?,
            HeaderValue::try_from(value.as_str()).map_err(internal_error)?,
        );
    }
    let response = client
        .send_following(OutboundRequest {
            method: Method::POST,
            url,
            query: Vec::new(),
            headers: header_map,
            body: RequestBody::Json(body),
            deadline: timeout.unwrap_or(client.limits.read_timeout),
        })
        .await
        .map_err(internal_error)?
        .buffered(client.limits.body_bytes)
        .await
        .map_err(internal_error)?;
    Ok(response)
}

async fn llama3_response(
    client: &ProxiedClient,
    call: &HandlerCall,
) -> Result<VertexPartnerResult, VertexAiError> {
    let messages_value = serde_json::to_value(&call.messages).map_err(internal_error)?;
    let mut body = Object::from_iter([
        (String::from("model"), Value::String(call.model.clone())),
        (String::from("messages"), messages_value.clone()),
    ]);
    body.extend(
        call.optional_params
            .iter()
            .map(|(key, value)| (key.clone(), value.clone())),
    );
    let response = send_raw(
        client,
        &call.url,
        Value::Object(body.clone()),
        &call.access_token,
        &call.headers,
        call.timeout,
    )
    .await?;
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).map_err(internal_error)?;
    let init = serde_json::from_value::<LoggingInit>(serde_json::json!({
        "model": call.model,
        "call_type": "completion",
        "start_time": "2026-01-01T00:00:00+00:00",
        "litellm_call_id": "vertex-partner",
        "function_id": "vertex-partner",
        "litellm_trace_id": "vertex-partner"
    }))
    .map_err(internal_error)?;
    let mut correlation = CorrelationContext::default();
    let mut logging = LoggingState::new(
        init,
        CorrelationSetup {
            context: &mut correlation,
            settings: CorrelationSettings::default(),
        },
        &redactor,
        || String::from("vertex-partner"),
        Duration::default,
    )
    .map_err(internal_error)?;
    let sink = DiscardLog;
    let env = PrePostEnv {
        debug: DebugSettings::default(),
        globals: GlobalFlags::default(),
        decision: Decision {
            content: false,
            key_info: false,
        },
        redactor: &redactor,
        log: &sink,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now: chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:05+00:00")
            .map_err(internal_error)?,
    };
    let messages: Vec<Json> = serde_json::from_value(messages_value).map_err(internal_error)?;
    let request_data: indexmap::IndexMap<String, Json> =
        serde_json::from_value(Value::Object(body)).map_err(internal_error)?;
    let optional_params: indexmap::IndexMap<String, Json> =
        serde_json::from_value(Value::Object(call.optional_params.clone()))
            .map_err(internal_error)?;
    let litellm_params = indexmap::IndexMap::new();
    let reply = betterlite_vertex::partner_response_config::llama::llama3_transform_response::<
        std::convert::Infallible,
    >(
        betterlite_vertex::partner_response_config::PartnerResponseInput {
            model: &call.model,
            starting_id: "vertex-partner",
            status: response.status,
            headers: &response.headers,
            body: &response.body,
            messages: &messages,
            request_data: &request_data,
            optional_params: &optional_params,
            litellm_params: &litellm_params,
            json_mode: None,
            now: betterlite_openai::compatible_wire::system_clock(),
            identifier: Uuid::new_v4,
            disable_add_prefix_to_prompt: false,
            state: &mut logging,
            env: &env,
        },
    )
    .map_err(|error| VertexAiError {
        status_code: error.status_code().unwrap_or(500),
        message: error.to_string(),
        headers: None,
    })?;
    let reply = serde_json::from_value(serde_json::to_value(reply).map_err(internal_error)?)
        .map_err(internal_error)?;
    Ok(VertexPartnerResult::Chat(Box::new(reply)))
}

fn internal_error(error: impl fmt::Display) -> VertexAiError {
    VertexAiError {
        status_code: 500,
        message: error.to_string(),
        headers: None,
    }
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
pub async fn completion(
    input: VertexPartnerInput,
    catalog: &ModelCatalog,
    handlers: &ProductionHandlers,
) -> Result<VertexPartnerResult, VertexAiError> {
    let configured =
        configured_credentials(input.vertex_credentials.as_ref()).map_err(|error| {
            VertexAiError {
                status_code: 500,
                message: error.to_string(),
                headers: None,
            }
        })?;
    let access_token = handlers
        .credentials
        .get_access_token(configured.as_ref(), input.vertex_project.as_deref())
        .await
        .map_err(|error| VertexAiError {
            status_code: 500,
            message: error.to_string(),
            headers: None,
        })?;
    let prepared = prepare_with_token(input, access_token, catalog)?;
    execute(&prepared, handlers).await
}
