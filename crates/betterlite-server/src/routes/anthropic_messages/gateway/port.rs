use std::str::from_utf8;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::messages_native_call::error::NativeMessagesFailure;
use betterlite_core::api::messages_native_call::seams::{
    NativeMessagesCall, NativeMessagesPort, NativeMessagesTarget,
};
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::messages_host_binding::error::MessagesHostError;
use betterlite_core::messages_host_binding::{MessagesHostConfig, MessagesHostReply};
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::{StreamResponse, UpstreamResponse};
use betterlite_logging::callback_logger::event::UpstreamRequest;
use betterlite_logging::logging_state::LoggingState;
use betterlite_prompts::arguments::json::{Json as PromptJson, Object as PromptObject};
use betterlite_provider::api::messages_native_prepare::anthropic_send::copilot::CopilotTarget;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::{
    FailureContext, MessagesFailure,
};
use betterlite_provider::api::messages_native_prepare::anthropic_send::request::deadline;
use betterlite_provider::api::messages_native_prepare::anthropic_send::send::AnthropicTarget;
use betterlite_vertex::vertex_messages::PROVIDER as VERTEX_PROVIDER;

use self::prepare::Target;
use super::host::{GatewayHost, logging_state};
use super::{GatewayMessagesConfig, GatewaySetupError};

mod prepare;
mod stream;
mod vertex;

type PortError = Box<NativeMessagesFailure>;
type Call = NativeMessagesCall<GatewayMessagesConfig>;

// The generic router constructs a port without a request state.
pub(crate) struct GatewayNativePort {
    pub(super) host: Result<Arc<GatewayHost>, Arc<GatewaySetupError>>,
}

impl GatewayNativePort {
    fn gateway(&self) -> Result<&Arc<GatewayHost>, MessagesFailure> {
        self.host
            .as_ref()
            .map_err(|error| MessagesFailure::plain(error.to_string()))
    }
}

#[async_trait]
impl NativeMessagesPort<GatewayMessagesConfig> for GatewayNativePort {
    #[cfg_attr(test, mutants::skip)]
    async fn execute(&self, call: Call) -> Result<MessagesEntryResult, NativeMessagesFailure> {
        let host = self.gateway().map_err(MessagesFailure::into_native)?;
        RequestPort {
            host,
            logging: None,
        }
        .execute(call)
        .await
    }
}

pub(super) struct RequestPort<'host> {
    pub(super) host: &'host GatewayHost,
    pub(super) logging: Option<Arc<Mutex<LoggingState>>>,
}

enum Reply<'config> {
    Host(&'config MessagesHostConfig),
    Json(&'static str),
}

#[async_trait]
impl NativeMessagesPort<GatewayMessagesConfig> for RequestPort<'_> {
    async fn execute(&self, call: Call) -> Result<MessagesEntryResult, NativeMessagesFailure> {
        let config = match &call.target {
            NativeMessagesTarget::Provider(config) => config,
            NativeMessagesTarget::OpenAiLike { cache_control_ttl } => {
                &GatewayMessagesConfig::Host(MessagesHostConfig::OpenAiLike {
                    cache_control_ttl: *cache_control_ttl,
                })
            }
        };
        let provider = if matches!(config, GatewayMessagesConfig::VertexAi) {
            VERTEX_PROVIDER
        } else {
            call.custom_llm_provider.as_str()
        };
        let context = FailureContext {
            model: &call.model,
            provider: Some(provider),
            redactor: &self.host.anthropic.redactor,
        };
        self.exchange(&call, config, &context)
            .await
            .map_err(|failure| *failure)
    }
}

impl RequestPort<'_> {
    async fn exchange(
        &self,
        call: &Call,
        config: &GatewayMessagesConfig,
        context: &FailureContext<'_>,
    ) -> Result<MessagesEntryResult, PortError> {
        let (request, reply) = match config {
            GatewayMessagesConfig::VertexAi => (
                vertex::prepare(self.host, call).await?,
                Reply::Json("Vertex Messages"),
            ),
            GatewayMessagesConfig::Host(host) => {
                let request =
                    prepare::request(self.host, call, context, Target::Host(host)).await?;
                (request, Reply::Host(host))
            }
            GatewayMessagesConfig::Anthropic => {
                let target = AnthropicTarget {
                    settings: &self.host.anthropic.settings,
                };
                let request =
                    prepare::request(self.host, call, context, Target::Provider(&target)).await?;
                (request, Reply::Json("messages"))
            }
            GatewayMessagesConfig::GithubCopilot => {
                let target = CopilotTarget {
                    runtime: Arc::clone(&self.host.subscription),
                };
                let request =
                    prepare::request(self.host, call, context, Target::Provider(&target)).await?;
                (request, Reply::Json("messages"))
            }
            GatewayMessagesConfig::Unbuilt(entry) => return Err(Box::new(not_built(entry))),
        };
        let response = self.send(call, request, context).await?;
        self.answer(response, reply, context, call.stream).await
    }

    async fn send(
        &self,
        call: &Call,
        mut request: OutboundRequest,
        context: &FailureContext<'_>,
    ) -> Result<StreamResponse, PortError> {
        request.deadline = deadline(&call.kwargs, call.stream)
            .map_err(|error| MessagesFailure::plain(error.to_string()).into_native())?;
        if let (Some(state), RequestBody::Json(body)) = (&self.logging, &request.body) {
            let sent = UpstreamRequest {
                url: request.url.clone(),
                headers: request.headers.clone(),
                body: body.clone(),
            };
            let mut held = state.lock().unwrap_or_else(PoisonError::into_inner);
            held.upstream_request = Some(sent);
            held.httpx_response = None;
        }
        self.host
            .anthropic
            .client
            .send_following(request)
            .await
            .map_err(|error| Box::new(context.transport(&error).into_native()))
    }

    async fn answer(
        &self,
        response: StreamResponse,
        reply: Reply<'_>,
        context: &FailureContext<'_>,
        streaming: bool,
    ) -> Result<MessagesEntryResult, PortError> {
        let limits = &self.host.anthropic.client.limits;
        let classify = |status, text: &str| match reply {
            Reply::Host(host) => host_status(host, status, text),
            Reply::Json(_) => context.status(status, text).into_native(),
        };
        if streaming {
            return stream::answer(response, limits, context, self.logging.as_deref(), classify)
                .await;
        }
        let upstream = response
            .buffered(limits.body_bytes)
            .await
            .map_err(|error| context.transport(&error).into_native())?;
        if upstream.status >= 400_u16 {
            return Err(Box::new(classify(
                upstream.status,
                from_utf8(&upstream.body).unwrap_or(""),
            )));
        }
        match reply {
            Reply::Host(host) => self.answered(host, upstream),
            Reply::Json(name) => {
                let body = serde_json::from_slice(&upstream.body);
                if let Some(state) = &self.logging {
                    let mut held = state.lock().unwrap_or_else(PoisonError::into_inner);
                    held.httpx_response = Some(upstream);
                }
                let message = body.map_err(|error| {
                    MessagesFailure::plain(format!("the {name} response is not JSON: {error}"))
                        .into_native()
                })?;
                Ok(MessagesEntryResult::Response(message))
            }
        }
    }

    fn answered(
        &self,
        config: &MessagesHostConfig,
        upstream: UpstreamResponse,
    ) -> Result<MessagesEntryResult, PortError> {
        let transform = |state: &mut LoggingState| {
            config.transform_response(MessagesHostReply {
                body: &upstream.body,
                status: upstream.status,
                limits: &ApiLimits::default(),
                state,
            })
        };
        let result = if let Some(state) = &self.logging {
            let mut logging = state.lock().unwrap_or_else(PoisonError::into_inner);
            let record = transform(&mut logging);
            logging.httpx_response = Some(upstream);
            record
        } else {
            let mut temporary =
                logging_state(&self.host.anthropic.redactor, (self.host.clock)())
                    .map_err(|error| MessagesFailure::plain(error.to_string()).into_native())?;
            transform(&mut temporary)
        };
        let record = result.map_err(|error| host_failure(&error))?;
        let answer = serde_json::to_value(&record)
            .and_then(serde_json::from_value)
            .map_err(|error| {
                MessagesFailure::plain(format!("the messages response is not JSON: {error}"))
                    .into_native()
            })?;
        Ok(MessagesEntryResult::Response(answer))
    }
}

fn prompt_request(call: &Call) -> Result<(Vec<PromptJson>, PromptObject), PortError> {
    serde_json::to_value((&call.messages, &call.optional_request_params))
        .and_then(serde_json::from_value)
        .map_err(|error| {
            Box::new(
                MessagesFailure::plain(format!("the messages request is not JSON: {error}"))
                    .into_native(),
            )
        })
}

fn not_built(entry: &'static str) -> NativeMessagesFailure {
    MessagesFailure::with_status(
        500_u16,
        "InternalServerError",
        DispatchError::NotBuilt { entry }.to_string(),
    )
    .into_native()
}

fn host_failure(error: &MessagesHostError) -> NativeMessagesFailure {
    NativeMessagesFailure {
        class: error.class_name().to_owned(),
        message: error.to_string(),
        status: Some(error.status_code().unwrap_or(500_u16)),
        kind: None,
        param: None,
        code: None,
    }
}

fn host_status(config: &MessagesHostConfig, status: u16, text: &str) -> NativeMessagesFailure {
    let exception = config.error_class(text, status);
    NativeMessagesFailure {
        class: exception.class_name.to_owned(),
        message: exception.message,
        status: Some(exception.status_code),
        kind: None,
        param: None,
        code: None,
    }
}
