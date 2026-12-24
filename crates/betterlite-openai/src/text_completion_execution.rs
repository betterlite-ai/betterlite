use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ::http::HeaderMap;
use betterlite_error::dispatch::{DispatchInput, RawException, RawExceptionBody, dispatch};
use betterlite_error::envelope::WireField;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::source::CatalogStore;
use betterlite_models::source::derived::CatalogDerived;
use betterlite_redact::secret::Redactor;
use betterlite_streaming::stream_chunk_shaping::creation::system_instant;
use serde_json::Value;
use uuid::Uuid;

use crate::chat::deployment::ChatDeployment;
use crate::completion_chat_bridge::CompletionEndpoint;
use crate::fireworks_ai_text_completion::extra_body::map_extra_body_params;
use crate::fireworks_ai_text_completion::request::project_completion_request;
use crate::text_completion_policy::transform_completion_request;
use crate::text_completion_request::{CompletionPrompt, CompletionRequest, PromptRefusal};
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
use self::failure::{CompletionFailure, INTERNAL_ERROR, transport_failure};
use self::http::{HttpCompletionConstructor, UpstreamFacts};

pub mod catalog;
pub mod failure;
pub mod http;
pub mod log;
mod tests;

const MISSING_PROMPT: &str =
    "Unmapped prompt format. The prompt must be a string, a list of strings or token ids.";

const INVALID_REQUEST_ERROR: &str = "invalid_request_error";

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

    // main.py's switch: a non-chat OpenAI model goes to the text-completion-openai identity
    pub async fn text_transport(
        &self,
        deployment: &ChatDeployment,
        request: &CompletionRequest,
        streamed: bool,
    ) -> Result<TransportRequest, CompletionFailure> {
        let route = self.route(deployment);
        let CompletionRoute::Text { model, provider } = &route else {
            return Err(CompletionFailure::route(&route));
        };
        let mut built = transport_request(deployment, request, model)?;
        if streamed {
            built
                .optional_params
                .insert(String::from("stream"), Value::Bool(true));
        }
        // the slot cannot await the capability lookup, so the Fireworks options translate here before begin
        if *provider == ProviderId::FireworksAi {
            let snapshot = self.model_cost.load();
            let mut capabilities = snapshot.catalog.as_ref();
            built.optional_params =
                map_extra_body_params(&mut capabilities, model, &built.optional_params).await;
        }
        Ok(built)
    }

    pub async fn send(
        &self,
        call: CompletionSend<'_>,
    ) -> Result<CompletionCallAnswer, CompletionFailure> {
        let facts = Arc::new(Mutex::new(None));
        let transport = self.transport(call.deployment, &facts);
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

// the prompt dispatch builds the messages the OpenAI handler transforms into the provider prompt
fn transport_request(
    deployment: &ChatDeployment,
    request: &CompletionRequest,
    model: &str,
) -> Result<TransportRequest, CompletionFailure> {
    let Some(messages) = request.prompt.messages() else {
        let message = String::from(MISSING_PROMPT);
        // main.py's own "Unmapped prompt format" Exception is the APIConnectionError shape; the empty list is the client's 400
        let empty = matches!(&request.prompt, CompletionPrompt::Empty);
        let error_type = match request.prompt.refusal() {
            Some(PromptRefusal::Unreadable) => Some(INTERNAL_ERROR),
            Some(PromptRefusal::Unmapped) | None => empty.then_some(INVALID_REQUEST_ERROR),
        };
        let status = if empty { 400 } else { 500 };
        return Err(CompletionFailure::new(status, error_type, message));
    };
    Ok(TransportRequest {
        model: Some(model.to_owned()),
        messages: Some(messages),
        api_key: deployment.api_key.clone(),
        api_base: Some(deployment.api_base.clone()),
        // a body timeout is the completion call's deadline; the deployment's applies only when the body names none
        timeout: request.timeout.unwrap_or(deployment.timeout_seconds),
        // main.py's text dispatch leaves the handler's organization at None, so no openai-organization header is sent
        organization: None,
        optional_params: request.optional_params().map_err(|error| {
            CompletionFailure::new(400, Some(INVALID_REQUEST_ERROR), error.to_string())
        })?,
        headers: None,
        acompletion: true,
    })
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
        error_type: answered(metadata.error_type),
        param: answered(metadata.param),
        message: status.message.clone(),
    }
}

// getattr(e, "type", "None") in the completion route's stream generator: a null field stays null, a missing one is the literal "None"
fn answered(field: WireField) -> Option<String> {
    match field {
        WireField::Text(text) => Some(text),
        WireField::Null => None,
        WireField::Missing(_) => Some(String::from("None")),
    }
}
