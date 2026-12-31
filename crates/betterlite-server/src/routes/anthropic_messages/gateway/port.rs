use std::str::from_utf8;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use async_trait::async_trait;
use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::messages_dispatch::MessagesPublicDispatch;
use betterlite_core::api::messages_dispatch::error::MessagesDispatchError;
use betterlite_core::api::messages_dispatch::records::MessagesDispatchInput;
use betterlite_core::api::messages_native_call::error::NativeMessagesFailure;
use betterlite_core::api::messages_native_call::records::MessagesNativeCallResult;
use betterlite_core::api::messages_native_call::seams::{
    McpExpansion, MessagesNativeCallSeams, NativeMessagesCall, NativeMessagesPort,
    NativeMessagesTarget,
};
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::messages_host_binding::error::MessagesHostError;
use betterlite_core::messages_host_binding::{MessagesHostConfig, MessagesHostReply};
use betterlite_http::proxy::{StreamResponse, UpstreamResponse};
use betterlite_logging::logging_state::LoggingState;
use betterlite_prompts::arguments::json::{Json as PromptJson, Object as PromptObject};
use betterlite_provider::api::messages_native_prepare::anthropic_send::copilot::CopilotTarget;
use betterlite_provider::api::messages_native_prepare::anthropic_send::failure::{
    FailureContext, MessagesFailure,
};
use betterlite_provider::api::messages_native_prepare::anthropic_send::live_target::LiveAnthropicTarget;
use betterlite_provider::api::messages_native_prepare::anthropic_send::request::deadline;
use betterlite_vertex::vertex_messages::PROVIDER as VERTEX_PROVIDER;

use self::prepare::Target;
use super::host::{GatewayHost, logging_state};
use super::policies::{GatewayBridge, GatewayBridgeCapabilities, GatewayMetadata};
use super::{GatewayMessagesConfig, GatewayParts};
use crate::state::shared::Shared;

mod logging;
mod prepare;
pub(super) mod stream;
mod transport;
mod vertex;

type PortError = Box<NativeMessagesFailure>;
type Call = NativeMessagesCall<GatewayMessagesConfig>;

pub(super) struct NativeRequest {
    pub(super) host: Arc<GatewayHost>,
    pub(super) logging: Option<Arc<Mutex<LoggingState>>>,
    pub(super) shared: Weak<Shared>,
    pub(super) superseded: Arc<AtomicBool>,
    pub(super) streams: Option<Arc<stream::StreamServices>>,
}

enum Reply<'config> {
    Host(&'config MessagesHostConfig),
    Json(&'static str),
}

#[async_trait]
impl NativeMessagesPort<GatewayMessagesConfig> for NativeRequest {
    async fn execute(&self, call: Call) -> Result<MessagesEntryResult, NativeMessagesFailure> {
        if call.stream
            && let Some(services) = &self.streams
            && let Err(error) = services.limits
        {
            return Err(MessagesFailure::plain(error.to_string()).into_native());
        }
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

impl NativeRequest {
    pub(super) async fn dispatch(
        &self,
        parts: &GatewayParts,
        mcp: &(dyn McpExpansion + Send + Sync),
        input: &MessagesDispatchInput,
    ) -> Result<MessagesNativeCallResult, MessagesDispatchError> {
        let host = &self.host;
        let catalogs = CatalogSources {
            patterns: &host.anthropic.patterns,
            runtime: &host.anthropic.source,
            packaged: &host.anthropic.source,
        };
        let metadata = GatewayMetadata {
            cost: &host.anthropic.map,
        };
        let bridge = GatewayBridge {
            capabilities: GatewayBridgeCapabilities {
                metadata: &metadata,
            },
        };
        let native_seams = MessagesNativeCallSeams {
            selector: &parts.selector,
            provider: &host.anthropic,
            bridge: &bridge,
            cache: &parts.cache,
            mcp,
            catalogs: &catalogs,
        };
        let answered = MessagesPublicDispatch {
            native: &native_seams,
        }
        .dispatch::<GatewayMessagesConfig, Self>(input, self)
        .await;
        answered.map(|answer| answer.outcome)
    }

    async fn exchange(
        &self,
        call: &Call,
        config: &GatewayMessagesConfig,
        context: &FailureContext<'_>,
    ) -> Result<MessagesEntryResult, PortError> {
        let host = &self.host;
        let (mut request, reply) = match config {
            GatewayMessagesConfig::VertexAi => (
                vertex::prepare(host, call).await?,
                Reply::Json("Vertex Messages"),
            ),
            GatewayMessagesConfig::Host(configured) => (
                prepare::request(host, call, context, Target::Host(configured)).await?,
                Reply::Host(configured),
            ),
            GatewayMessagesConfig::Anthropic => {
                let target = LiveAnthropicTarget {
                    secrets: &host.secrets,
                    use_bearer_for_custom_base: host.use_bearer_for_custom_base,
                };
                let request =
                    prepare::request(host, call, context, Target::Provider(&target)).await?;
                (request, Reply::Json("messages"))
            }
            GatewayMessagesConfig::GithubCopilot => {
                let target = CopilotTarget {
                    runtime: Arc::clone(&host.subscription),
                };
                let request =
                    prepare::request(host, call, context, Target::Provider(&target)).await?;
                (request, Reply::Json("messages"))
            }
            GatewayMessagesConfig::Unbuilt(entry) => return Err(Box::new(not_built(entry))),
        };
        request.deadline = deadline(&call.kwargs, call.stream)
            .map_err(|error| MessagesFailure::plain(error.to_string()).into_native())?;
        logging::record(self, &request, &call.custom_llm_provider)?;
        let response = transport::client(self, call.stream)
            .await?
            .send_following(request)
            .await
            .map_err(|error| context.transport(&error).into_native())?;
        self.answer(response, reply, context, call.stream).await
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
            return stream::answer(response, self, context, classify).await;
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
