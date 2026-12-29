use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ::http::HeaderMap;
use betterlite_config::sections::agent_host_settings::Settings;
use betterlite_error::dispatch::{DispatchInput, RawException, RawExceptionBody, dispatch};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::source::CatalogStore;
use betterlite_models::source::derived::CatalogDerived;
use betterlite_redact::secret::Redactor;
use betterlite_streaming::stream_chunk_shaping::creation::system_instant;
use serde_json::Value;
use uuid::Uuid;

use crate::chat::deployment::ChatDeployment;
use crate::completion_chat_bridge::CompletionEndpoint;
use crate::fireworks_ai_text_completion::request::project_completion_request;
use crate::openai_base_config::{CatalogCapabilities, Object};
use crate::text_completion_policy::transform_completion_request;
use crate::text_completion_request::CompletionRequest;
use crate::text_completion_response::CompletionResponse;
use crate::text_completion_transport::call::{
    TextCompletionOutcome, TextCompletionReply, TextCompletionRequest as TransportRequest,
};
use crate::text_completion_transport::error::TextCompletionFailure;
use crate::text_completion_transport::logging::CompletionLogger;
use crate::text_completion_transport::sdk::{SdkError, StatusError};
use crate::text_completion_transport::stream::CompletionStream;
use crate::text_completion_transport::{TextCompletionConfigs, TextCompletionTransport};
use crate::together_ai_completion;

use self::catalog::{CompletionCatalog, CompletionRoute, route_for};
use self::failure::{
    CompletionFailure, INTERNAL_ERROR, PreparationError, exception_text, transport_failure,
};
use self::http::{HttpCompletionConstructor, UpstreamFacts};
use self::request::{Parameters, fim_request, transport_request};

pub mod catalog;
pub mod failure;
pub mod http;
pub mod log;
pub mod request;
mod tests;

// main.py's text completion switch reaches these four provider tags; Together and Fireworks run their own configs
const TRANSFORMS: TextCompletionConfigs = TextCompletionConfigs {
    open_ai: transform_completion_request,
    fireworks_ai: project_completion_request,
    together_ai: together_ai_completion::transform_completion_request,
    text_completion_inception: transform_completion_request,
};

pub struct CompletionAnswer {
    pub response: Box<CompletionResponse>,
    pub upstream_headers: HeaderMap,
    pub upstream_time: Duration,
}

pub enum CompletionCallAnswer {
    Buffered(CompletionAnswer),
    Streamed(CompletionStreamAnswer),
}

pub struct CompletionStreamAnswer {
    pub stream: CompletionStream,
    pub upstream_headers: HeaderMap,
    pub upstream_time: Duration,
}

pub struct CompletionExecutor {
    pub client: ProxiedClient,
    // each route reads the chat and text sets grown over every map this store has held
    pub model_cost: Arc<CatalogStore>,
    pub catalog: CatalogDerived<CompletionCatalog>,
}

pub struct CompletionSend<'call> {
    pub deployment: &'call ChatDeployment,
    pub request: TransportRequest,
    pub streamed: bool,
    pub redactor: &'call Redactor,
    pub logger: &'call mut (dyn CompletionLogger + Send),
}

impl CompletionExecutor {
    #[must_use]
    pub fn new(client: ProxiedClient, model_cost: Arc<CatalogStore>) -> Self {
        Self {
            client,
            model_cost,
            catalog: CatalogDerived::default(),
        }
    }

    #[must_use]
    pub fn endpoint(&self, deployment: &ChatDeployment) -> CompletionEndpoint {
        if matches!(self.route(deployment), CompletionRoute::Text { .. }) {
            CompletionEndpoint::Text
        } else {
            CompletionEndpoint::Chat
        }
    }

    fn route(&self, deployment: &ChatDeployment) -> CompletionRoute {
        let snapshot = self.model_cost.load();
        let sets = self.catalog.get(&snapshot, CompletionCatalog::grown);
        route_for(deployment, &sets)
    }

    pub async fn text_transport(
        &self,
        deployment: &ChatDeployment,
        request: &CompletionRequest,
        streamed: bool,
        agent_hosts: &Settings,
    ) -> Result<TransportRequest, CompletionFailure> {
        self.prepare_text(deployment, request, agent_hosts, (streamed, None))
            .await
            .map_err(|error| match error {
                PreparationError::Unsupported(_) | PreparationError::Together(_) => {
                    CompletionFailure::new(400, Some(request::UNSET_TYPE), error.to_string())
                }
                PreparationError::Request(failure) => failure,
            })
    }

    // main.py's switch: a non-chat OpenAI model goes to the text-completion-openai identity
    pub async fn prepare_text(
        &self,
        deployment: &ChatDeployment,
        request: &CompletionRequest,
        agent_hosts: &Settings,
        (streamed, prepared): (bool, Option<&Object>),
    ) -> Result<TransportRequest, PreparationError> {
        let snapshot = self.model_cost.load();
        let sets = self.catalog.get(&snapshot, CompletionCatalog::grown);
        let route = route_for(deployment, &sets);
        let CompletionRoute::Text { model, provider } = &route else {
            return Err(PreparationError::Request(CompletionFailure::route(&route)));
        };
        let mut built = transport_request(deployment, request, model)?;
        if *provider == ProviderId::TextCompletionInception {
            fim_request(&mut built, request, agent_hosts)?;
        }
        if let Some(options) = prepared {
            built.optional_params.clone_from(options);
            return Ok(built);
        }
        let params = request::parameters(request, deployment, streamed)?;
        let fields = &request.passthrough;
        let info = fields
            .get("model_info")
            .and_then(|info| info.get("base_model"));
        let hint = fields.get("base_model").or(info).and_then(Value::as_str);
        let preparation = Parameters {
            model,
            provider: *provider,
            base_model: hint.or(match &deployment.base_model {
                Some(Json::Text(name)) => Some(name.as_str()),
                Some(_) | None => None,
            }),
            supported: Vec::new(),
            capabilities: &snapshot.catalog,
            catalog: &CatalogCapabilities {
                chat_models: sets.chat_models.clone(),
                text_models: sets.text_models.clone(),
            },
            defaults: deployment.drop_policy.clone(),
            global_drop_params: deployment.global_drop_params,
        };
        built.optional_params = request::prepare(preparation, params).await?;
        Ok(built)
    }

    pub async fn send(
        &self,
        call: CompletionSend<'_>,
    ) -> Result<CompletionCallAnswer, CompletionFailure> {
        let facts = Arc::new(Mutex::new(None));
        // a provider branch may resolve a key past the deployment's own, and the SDK sends the key its call carries
        let mut keyed = call.deployment.clone();
        keyed.api_key.clone_from(&call.request.api_key);
        let transport = self.transport(&keyed, &facts);
        let provider = self.route(call.deployment).text_provider();
        let streamed = call.streamed;
        let outcome = drive(&transport, call, provider).await?;
        let captured = facts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .unwrap_or_default();
        match outcome {
            TextCompletionOutcome::Buffered(reply) if !streamed => {
                Ok(CompletionCallAnswer::Buffered(CompletionAnswer {
                    response: Box::new(read_reply(reply)?),
                    upstream_headers: captured.headers,
                    upstream_time: captured.elapsed,
                }))
            }
            TextCompletionOutcome::Stream(stream) if streamed => {
                Ok(CompletionCallAnswer::Streamed(CompletionStreamAnswer {
                    stream,
                    upstream_headers: captured.headers,
                    upstream_time: captured.elapsed,
                }))
            }
            TextCompletionOutcome::Buffered(_) => Err(CompletionFailure::new(
                500,
                Some(INTERNAL_ERROR),
                String::from("the provider answered a stream request with a buffered completion"),
            )),
            TextCompletionOutcome::Stream(_) => Err(CompletionFailure::new(
                500,
                Some(INTERNAL_ERROR),
                String::from("the provider answered a buffered request with a byte stream"),
            )),
        }
    }

    fn transport(
        &self,
        deployment: &ChatDeployment,
        facts: &Arc<Mutex<Option<UpstreamFacts>>>,
    ) -> TextCompletionTransport<HttpCompletionConstructor> {
        TextCompletionTransport {
            constructor: HttpCompletionConstructor {
                client: self.client.clone(),
                authorization: deployment.credential(),
                facts: Arc::clone(facts),
            },
            configs: TRANSFORMS,
            now: system_instant,
            next_id: Uuid::new_v4,
        }
    }
}

fn read_reply(reply: TextCompletionReply) -> Result<CompletionResponse, CompletionFailure> {
    serde_json::from_value::<CompletionResponse>(reply.response).map_err(|source| {
        CompletionFailure::new(
            500,
            Some(INTERNAL_ERROR),
            format!("the provider completion could not be read: {source}"),
        )
    })
}

async fn drive(
    transport: &TextCompletionTransport<HttpCompletionConstructor>,
    call: CompletionSend<'_>,
    provider: ProviderId,
) -> Result<TextCompletionOutcome, CompletionFailure> {
    let redactor = call.redactor;
    let begun = transport
        .begin(call.request, provider, &mut *call.logger)
        .map_err(|failure| transport_failure(failure, redactor))?;
    // atext_completion re-raises a raw status error through exception_type, which forwards the error object the SDK parsed
    let sent = transport
        .send(&begun, None)
        .await
        .map_err(|failure| match failure {
            TextCompletionFailure::Raw(SdkError::Status(status)) => {
                status_failure(&status, redactor)
            }
            other @ (TextCompletionFailure::Wrapped(_) | TextCompletionFailure::Raw(_)) => {
                transport_failure(other, redactor)
            }
        })?;
    transport
        .finish(&begun, sent, &mut *call.logger)
        .map_err(|failure| transport_failure(failure, redactor))
}

// _map_openai_exception hands getattr(original_exception, "body", None) to 400, 422, 429 and 500, so their type and param follow it
fn status_failure(status: &StatusError, redactor: &Redactor) -> CompletionFailure {
    let class = dispatch(
        &DispatchInput::Raw(Box::new(RawException {
            model: String::new(),
            custom_llm_provider: String::from("openai"),
            error_str: status.message.clone(),
            status_code: status.status,
            status_code_is_synthesized: false,
            message: None,
            body: Some(RawExceptionBody {
                kind: status.error_type.clone(),
                param: status.param.clone(),
                code: status.code.clone(),
                message: None,
                error: None,
            }),
            exception_type: String::new(),
        })),
        redactor,
    );
    let metadata = class.metadata();
    CompletionFailure {
        status: metadata.status_code,
        error_type: exception_text(metadata.error_type),
        param: exception_text(metadata.param),
        message: status.message.clone(),
    }
}
