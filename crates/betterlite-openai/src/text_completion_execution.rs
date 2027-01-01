use std::mem::take;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ::http::HeaderMap;
use betterlite_config::sections::agent_host_settings::Settings;
use betterlite_error::dispatch::{DispatchInput, RawException, RawExceptionBody, dispatch};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::source::derived::CatalogDerived;
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use betterlite_redact::secret::Redactor;
use betterlite_streaming::stream_chunk_shaping::creation::system_instant;
use serde_json::Value;
use uuid::Uuid;

use crate::chat::deployment::ChatDeployment;
use crate::completion_chat_bridge::CompletionEndpoint;
use crate::fireworks_ai_text_completion::extra_body::map_extra_body_params;
use crate::fireworks_ai_text_completion::request::project_completion_request;
use crate::text_completion_policy::transform_completion_request;
use crate::text_completion_request::CompletionRequest;
use crate::text_completion_response::CompletionResponse;
use crate::text_completion_transport::call::{
    TextCompletionOutcome, TextCompletionReply, TextCompletionRequest as TransportRequest,
};
use crate::text_completion_transport::error::TextCompletionFailure;
use crate::text_completion_transport::logging::CompletionLogger;
use crate::text_completion_transport::logging::SecretHeaders;
use crate::text_completion_transport::sdk::{SdkError, StatusError};
use crate::text_completion_transport::stream::CompletionStream;
use crate::text_completion_transport::{TextCompletionConfigs, TextCompletionTransport};
use crate::together_ai_completion;

use self::catalog::{CompletionCatalog, CompletionRoute, route_for};
use self::failure::PreparationError;
use self::failure::{CompletionFailure, INTERNAL_ERROR, exception_text, transport_failure};
use self::http::{HttpCompletionConstructor, UpstreamFacts};
use self::request::prepared::{PreparedOptions, PreparedText};
use self::request::{fim_request, transport_request};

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
    // each route reads the store's chat and text sets, grown over every map it has held
    pub model_cost: Arc<CatalogStore>,
    // the store's sets in the shape route_for reads, copied once per snapshot
    pub catalog: CatalogDerived<CompletionCatalog>,
}

pub struct CompletionSend<'call> {
    pub deployment: &'call ChatDeployment,
    pub request: PreparedText,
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

    #[must_use]
    pub fn sets(&self, snapshot: &Arc<CatalogSnapshot>) -> Arc<CompletionCatalog> {
        let grown = self.model_cost.model_sets(snapshot);
        self.catalog.get(snapshot, |_, _| CompletionCatalog {
            chat_models: grown.openai_chat.clone(),
            text_models: grown.openai_text_completion.clone(),
        })
    }

    fn route(&self, deployment: &ChatDeployment) -> CompletionRoute {
        let snapshot = self.model_cost.load();
        let sets = self.sets(&snapshot);
        route_for(deployment, &sets)
    }

    // main.py's switch: a non-chat OpenAI model goes to the text-completion-openai identity
    pub async fn text_transport(
        &self,
        deployment: &ChatDeployment,
        request: &CompletionRequest,
        streamed: bool,
        agent_hosts: &Settings,
    ) -> Result<PreparedText, CompletionFailure> {
        self.prepare_text(deployment, request, agent_hosts, (streamed, None))
            .await
            .map_err(|error| match error {
                PreparationError::Unsupported(_) | PreparationError::Together(_) => {
                    CompletionFailure::new(400, Some(request::UNSET_TYPE), error.to_string())
                }
                PreparationError::Request(failure) => failure,
            })
    }

    pub async fn prepare_text(
        &self,
        deployment: &ChatDeployment,
        input: &CompletionRequest,
        agent_hosts: &Settings,
        (streamed, prepared): (bool, Option<&PreparedOptions>),
    ) -> Result<PreparedText, PreparationError> {
        let snapshot = self.model_cost.load();
        let sets = self.sets(&snapshot);
        let route = route_for(deployment, &sets);
        let CompletionRoute::Text { model, provider } = &route else {
            return Err(PreparationError::Request(CompletionFailure::route(&route)));
        };
        let mut request = transport_request(deployment, input, model)?;
        if *provider == ProviderId::TextCompletionInception {
            fim_request(&mut request, input, agent_hosts)?;
        }
        let PreparedOptions { params, headers } = if let Some(options) = prepared {
            options.clone()
        } else {
            let catalog = (snapshot.catalog.as_ref(), sets.as_ref());
            request::provider_options(deployment, input, streamed, (model, *provider), catalog)
                .await?
        };
        request.optional_params = params;
        Ok(PreparedText { request, headers })
    }

    pub async fn send(
        &self,
        mut call: CompletionSend<'_>,
    ) -> Result<CompletionCallAnswer, CompletionFailure> {
        let facts = Arc::new(Mutex::new(None));
        let transport = self.transport(&mut call, &facts);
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
        call: &mut CompletionSend<'_>,
        facts: &Arc<Mutex<Option<UpstreamFacts>>>,
    ) -> TextCompletionTransport<HttpCompletionConstructor> {
        let mut deployment = call.deployment.clone();
        deployment.api_key.clone_from(&call.request.request.api_key);
        call.request.request.headers = Some(SecretHeaders::default());
        let mut state = facts.lock().unwrap_or_else(PoisonError::into_inner);
        state.get_or_insert_default().extra = take(&mut call.request.headers);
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
        .begin(call.request.request, provider, &mut *call.logger)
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
