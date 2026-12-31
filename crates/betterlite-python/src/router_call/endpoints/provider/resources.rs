use super::{
    Answer, Executor, GenericCallExecutor, GenericError, GenericOutcome, GenericRequest, Json,
    RequestMap, RouteMetadata, RuntimeApiBase, SessionState, async_trait,
    batches::Batches,
    convert,
    error::{EndpointError, internal, provider_status, status},
    fields::take_text_map,
    files, media,
    relay::Relay,
    response_usage::ResponseTokens,
    text_options, text_reply, text_stream,
    text_stream::pricing::Route,
};
use crate::cost::engine::Engine;
use crate::cost::settings::{Settings, SettingsWire};
use crate::embeddings::{
    convert::{EmbeddingArguments, EmbeddingCallWire, EmbeddingSettingsWire},
    response::routed_answer,
    session::EmbeddingSession,
};
use crate::images::session::ImageSession;
use crate::moderation::{
    session::TextSession,
    text::{self, TextAnswer},
};
use crate::responses::{convert::CallPayload, dispatch, error::Failure};
use betterlite_config::sections::{Section as _, openai_credentials};
use betterlite_core::api::container_file_endpoints::call::DEFAULT_TIMEOUT_SECONDS;
use betterlite_core::api::response_synthetic_events::builder::build_unstamped_events;
use betterlite_core::api::responses_create::bridge::Created;
use betterlite_core::api::responses_stream_driver::synthetic::CHUNK_SIZE;
use betterlite_models::call_helpers::headers::{HeaderSource, process_response_headers};
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::source::CatalogSnapshot;
use betterlite_openai::credentials::LiteLlmGlobals;
use betterlite_openai::files::error::StatusError;
use betterlite_sdk::completion_request::ports::RetainedPricing;
use betterlite_sdk::router_container::{
    client::ContainerClient,
    container_executors,
    sdk::ContainerSdk,
    stack::{Configs, NoCosts, SessionClock},
    transport::AsyncTransport,
};
use chrono::Utc;
use std::{sync::Arc, time::Duration};
pub(super) struct Resources {
    text: TextSession,
    costs: Arc<Engine>,
    registered: Arc<RetainedPricing>,
    embeddings: EmbeddingSession,
    images: ImageSession,
    batches: Batches,
    tokens: Arc<ResponseTokens>,
}
pub(in crate::router_call) type Costs = (SettingsWire, Arc<RetainedPricing>);
pub(super) fn cost_engine(
    snapshot: Arc<CatalogSnapshot>,
    wire: SettingsWire,
) -> Result<Engine, GenericError> {
    let settings = Settings::build(wire).map_err(internal)?;
    settings.lookup.model_cost.store(snapshot);
    Ok(Engine { settings })
}
impl Resources {
    pub(super) fn build(
        settings: &str,
        state: &SessionState,
        (wire, registered): Costs,
    ) -> Result<Self, GenericError> {
        let mut embeddings = EmbeddingSession::build(settings).map_err(internal)?;
        embeddings.client = state.client.clone();
        let mut text = TextSession::build(settings).map_err(internal)?;
        text.client = state.client.clone();
        text.executor.client = state.client.clone();
        Ok(Self {
            costs: Arc::new(cost_engine(text.model_cost.load(), wire)?),
            registered,
            text,
            embeddings,
            images: ImageSession {
                environment: state.environment.clone(),
                client: state.client.clone(),
                redactor: state.redactor.clone(),
            },
            batches: Batches::build(settings, state)?,
            tokens: Arc::new(ResponseTokens::build(state).map_err(internal)?),
        })
    }
    pub(super) async fn invoke(
        &self,
        name: &str,
        args: RequestMap,
        state: &Arc<SessionState>,
    ) -> Answer {
        match name {
            "text_completion" => self.text(args, false).await,
            "atext_completion" => self.text(args, true).await,
            "responses" | "aresponses" => responses(state, args, &self.tokens).await,
            "aimage_edit" => files::edit(state, &self.images, args).await,
            "acreate_file" => files::upload(state, args).await,
            "acreate_batch" | "aretrieve_batch" | "acancel_batch" | "alist_batches" => {
                self.batches.call(name, args).await
            }
            other => Err(GenericError::UnknownCallType(other.to_owned())),
        }
    }
    pub(super) async fn embedding(
        &self,
        name: &str,
        args: RequestMap,
        state: &SessionState,
    ) -> Answer {
        let wire = embedding_wire(args, state)?;
        let answer = routed_answer(&self.embeddings, wire, name == "aembedding")
            .await
            .map_err(media::embedding_error)?;
        let provider = answer.response_headers.into_iter().collect();
        let additional = process_response_headers(HeaderSource::Upstream(&provider));
        let mut hidden = answer.hidden_params;
        hidden.insert("additional_headers".to_owned(), Json::Object(additional));
        let response = RequestMap::from([
            ("object".to_owned(), Json::Text(answer.object)),
            ("model".to_owned(), Json::Text(answer.model)),
            ("usage".to_owned(), answer.usage),
            ("data".to_owned(), Json::List(answer.data)),
            ("_hidden_params".to_owned(), Json::Object(hidden)),
        ]);
        Ok(GenericOutcome::Json(Json::Object(response)))
    }
    async fn text(&self, mut args: RequestMap, asynchronous: bool) -> Answer {
        let complete_response = text_reply::take_complete_response(&mut args)?;
        let route = Route::take(&mut args, &self.text, &self.registered, Utc::now)?;
        let original_messages = text_options::project_prompt(&mut args)?;
        let mut wire = text_options::prepare(args, &self.text).await?;
        if route.as_ref().is_some_and(|plan| plan.chat.is_some()) {
            wire.arguments.custom_llm_provider = Some("text-completion-openai".to_owned());
        }
        let globals = GlobalCredentials::default();
        let answer = text::prepare(&self.text, wire.arguments, &globals, None, true)
            .await
            .map_err(|error| GenericError::from(*error.0))?;
        match answer {
            TextAnswer::Text { response } => Ok(GenericOutcome::Json(convert(&response)?)),
            buffered @ TextAnswer::Chunks { .. } => Ok(GenericOutcome::Json(convert(&buffered)?)),
            TextAnswer::Pending(pending) => {
                let (deployment, mut prepared) = *pending;
                prepared.request.acompletion = asynchronous;
                // Token ID prompts have no text messages for the estimator.
                let output = text_stream::Output {
                    route,
                    costs: Arc::clone(&self.costs),
                    late_usage: false,
                    complete: complete_response,
                    prompt: convert(&prepared.request.messages).ok().flatten(),
                    tokens: Arc::clone(&self.tokens),
                };
                text_stream::open(&self.text, &deployment, prepared, output).await
            }
            TextAnswer::Chat { messages: fallback } => {
                let messages = original_messages.unwrap_or(fallback);
                let complete = Json::Bool(complete_response);
                let fields = RequestMap::from([
                    ("router_chat_messages".to_owned(), Json::List(messages)),
                    ("complete_response".to_owned(), complete),
                ]);
                Ok(GenericOutcome::Json(Json::Object(fields)))
            }
        }
    }
}
fn embedding_wire(
    mut args: RequestMap,
    state: &SessionState,
) -> Result<EmbeddingCallWire, GenericError> {
    let mut headers = take_text_map(&mut args, "headers")?;
    headers.extend(take_text_map(&mut args, "extra_headers")?);
    let mut arguments: EmbeddingArguments = convert(&args)?;
    arguments.headers = Some(headers);
    arguments
        .litellm_call_id
        .get_or_insert_with(|| (state.executor.next_id)().to_string());
    Ok(EmbeddingCallWire {
        arguments,
        settings: EmbeddingSettingsWire {
            api_base: None,
            api_key: None,
            openai_key: None,
            drop_params: Some(state.drop_params),
        },
    })
}
async fn responses(
    state: &Arc<SessionState>,
    args: RequestMap,
    tokens: &Arc<ResponseTokens>,
) -> Answer {
    let request = RequestMap::from([("request".to_owned(), Json::Object(args))]);
    let text = serde_json::to_string(&request).map_err(EndpointError::Invalid)?;
    let call = CallPayload::read(&text).map_err(|error| status(Some(400), error.to_string()))?;
    let created = dispatch::run(state, &call)
        .await
        .map_err(|error| response_error(error, state))?;
    match created {
        Created::Responses(reply) => {
            let mut fields: RequestMap = convert(&reply.response)?;
            fields.insert("_hidden_params".to_owned(), Json::Object(reply.hidden));
            Ok(GenericOutcome::Json(Json::Object(fields)))
        }
        Created::Raw(raw) => Ok(GenericOutcome::Json(convert(&raw)?)),
        Created::Live(live) => Ok(tokens.stream(live.setup, live.source)),
        Created::Synthetic(mut answer) => {
            let events =
                build_unstamped_events(&mut answer.response, CHUNK_SIZE).map_err(internal)?;
            let mut items = Vec::with_capacity(events.len());
            for event in events {
                items.push(serde_json::to_vec(&event).map_err(EndpointError::Invalid)?);
            }
            Ok(GenericOutcome::Stream(Box::new(Relay::synthetic(items)?)))
        }
        Created::Chat(_) => Err(status(
            Some(500),
            String::from("expected a responses result"),
        )),
    }
}
pub(super) fn containers(
    state: &SessionState,
    lookup: &Arc<RuntimeApiBase>,
) -> Result<Vec<(String, Executor)>, GenericError> {
    let settings = openai_credentials::Raw::default()
        .convert(&state.environment)
        .map_err(internal)?;
    let globals = LiteLlmGlobals {
        api_base: state.globals.api_base.clone(),
        api_key: state.globals.api_key.clone(),
        openai_key: None,
        organization: state.defaults.organization.clone(),
    };
    let configs = Configs::new(
        settings,
        globals,
        state.defaults.api_keys.first().cloned(),
        Arc::new(NoCosts),
    );
    let sdk: Arc<dyn ContainerSdk> = Arc::new(ContainerClient {
        configs,
        transport: AsyncTransport {
            client: state.client.clone(),
            deadline: Duration::from_secs(DEFAULT_TIMEOUT_SECONDS),
        },
        timeout_seconds: Duration::from_secs(DEFAULT_TIMEOUT_SECONDS).as_secs_f64(),
        redactor: Arc::new(state.redactor.clone()),
        clock: SessionClock::start(),
    });
    Ok(container_executors(&sdk)
        .into_iter()
        .map(|(name, executor)| {
            let stamped: Executor = Arc::new(ContainerMetadata {
                executor,
                lookup: Arc::clone(lookup),
            });
            (name, stamped)
        })
        .collect())
}
struct ContainerMetadata {
    executor: Executor,
    lookup: Arc<RuntimeApiBase>,
}

#[async_trait]
impl GenericCallExecutor for ContainerMetadata {
    async fn call(&self, request: GenericRequest) -> Answer {
        let metadata = RouteMetadata::from_args(&request.args, &self.lookup);
        let mut outcome = self.executor.call(request).await?;
        metadata.stamp(&mut outcome);
        Ok(outcome)
    }
}
pub(super) const ENDPOINTS: &str = "text_completion atext_completion embedding aembedding \
image_generation aimage_generation moderation aimage_edit aresponses responses aretrieve_batch \
acreate_batch acancel_batch alist_batches acreate_file vector_store_create avector_store_create \
avector_store_search vector_store_search";
fn response_error(error: Failure, state: &SessionState) -> GenericError {
    if let Failure::Create(create) = error {
        let raw = create.sdk_failure(&state.redactor);
        let details = StatusError {
            status: raw.status,
            message: raw.message,
            error_type: raw.kind,
            param: raw.param,
            code: raw.code,
        };
        provider_status(details, &create.model, &state.redactor, None)
    } else {
        let payload = error.payload(&state.redactor);
        status(payload.status_code, payload.message)
    }
}
