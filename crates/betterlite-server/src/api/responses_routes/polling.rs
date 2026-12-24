use super::handler::CreateState;
pub(crate) use super::poll_cache::store;
use super::processing::respond;
use crate::api::responses_read_routes::error::internal;
use crate::auth::auth_identity::AuthContext;
use crate::pre_call::step_port::PreCallOutput;
use async_trait::async_trait;
use axum::{
    Json,
    response::{IntoResponse as _, Response},
};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::responses_poll_state::{
    access::PollOwner,
    generate_polling_id,
    record::PolledResponse,
    selection::{
        DeploymentProjection, DeploymentProvider, PollingRequest, should_use_polling_for_request,
    },
    store::NewPollRequest,
};
use betterlite_core::api::responses_poll_stream::{
    clock::SystemClock,
    ports::{
        ClientInbound, PollChunkSource, PollProcessCall, PollProcessed, PollProcessorError,
        PollRequest, PollRequestProcessor, PollScope,
    },
    worker::BackgroundStreaming,
};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json as DecisionJson;
use betterlite_openai::openai_base_config::Object;
use betterlite_tokenizer::count::Counter;
use futures_util::{StreamExt as _, stream::BoxStream};
use http::{header::CONTENT_TYPE, request::Parts};
use indexmap::IndexMap;
use std::future::pending;
use std::sync::{Arc, Mutex};
use tokio_util::task::TaskTracker;
use uuid::Uuid;

pub(super) fn selected(state: &CreateState, data: &Object) -> bool {
    let model = data
        .get("model")
        .and_then(|value| value.as_str())
        .unwrap_or_default();
    let deployments: Vec<_> = state
        .server
        .executor
        .deployments
        .iter()
        .filter(|deployment| deployment.model_group == model)
        .map(|deployment| DeploymentProvider {
            model: Some(deployment.litellm_model.as_str()),
            custom_llm_provider: None,
        })
        .collect();
    let indices: Vec<_> = (0..deployments.len()).collect();
    should_use_polling_for_request(
        PollingRequest {
            model,
            background: data
                .get("background")
                .is_some_and(|value| value.as_bool() == Some(true)),
            redis_available: state.server.responses_polling.cache.is_some(),
        },
        &state.server.config.sections.responses_poll_state,
        Some(&DeploymentProjection {
            indices: &indices,
            deployments: &deployments,
        }),
    )
}

pub(super) async fn admit(
    state: Arc<CreateState>,
    prepared: PreCallOutput,
    context: Option<AuthContext>,
    parts: &Parts,
    client_model: Option<String>,
) -> Response {
    let Some(tasks) = parts.extensions.get::<TaskTracker>().cloned() else {
        return internal("background task tracker unavailable");
    };
    let counter = parts.extensions.get::<Arc<Counter>>().cloned();
    let Ok(data) = transcode(&prepared.data) else {
        return internal("invalid polling data");
    };
    let (polling_id, queued) = match queue(&state, &prepared.data, context.as_ref()).await {
        Ok(queued) => queued,
        Err(error) => return *error,
    };
    let scope = PollScope {
        method: parts.method.to_string(),
        path: parts.uri.path().to_owned(),
        headers: parts
            .headers
            .iter()
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|text| (name.to_string(), text.to_owned()))
            })
            .collect(),
        body: Vec::new(),
    };
    let processor = BackgroundProcessor {
        state,
        context,
        logging: Mutex::new(Some(prepared.logging)),
        client_model,
        counter,
    };
    tasks.spawn(worker(processor, polling_id, data, scope));
    Json(queued).into_response()
}

async fn queue(
    state: &CreateState,
    data: &Object,
    context: Option<&AuthContext>,
) -> Result<(String, PolledResponse), Box<Response>> {
    let Ok(metadata) = data.get("metadata").map(transcode).transpose() else {
        return Err(Box::new(internal("invalid polling metadata")));
    };
    let owner = context.map(|auth| {
        PollOwner::from_principal(
            &auth.principal,
            auth.principal.credential_ref.key_id.as_deref().or(auth
                .principal
                .credential_ref
                .token_id
                .as_deref()),
        )
    });
    let polling_id = generate_polling_id(Uuid::new_v4());
    let response = state
        .server
        .responses_polling
        .create_initial_state(NewPollRequest {
            polling_id: &polling_id,
            created_at: chrono::Utc::now().timestamp(),
            metadata,
            owner,
        })
        .await;
    let Ok(queued) = response else {
        return Err(Box::new(internal("could not create polling state")));
    };
    Ok((polling_id, queued))
}

async fn worker(
    processor: BackgroundProcessor,
    polling_id: String,
    data: IndexMap<String, DecisionJson>,
    scope: PollScope,
) {
    let state = &processor.state;
    let result = BackgroundStreaming {
        polling_id: &polling_id,
        data,
        request: PollRequest {
            scope,
            inbound: Box::new(Disconnected),
        },
        store: &state.server.responses_polling,
        processor: &processor,
        clock: &SystemClock::started(),
        redactor: &state.server.executor.redactor,
    }
    .run()
    .await;
    if let Err(error) = result {
        tracing::warn!(%error, "polling worker could not persist its result");
    }
}

pub(super) struct Disconnected;
#[async_trait]
impl ClientInbound for Disconnected {
    async fn receive(&mut self) {
        pending::<()>().await;
    }
}
struct BackgroundProcessor {
    state: Arc<CreateState>,
    context: Option<AuthContext>,
    logging: Mutex<Option<LoggingState>>,
    client_model: Option<String>,
    counter: Option<Arc<Counter>>,
}
#[async_trait]
impl PollRequestProcessor for BackgroundProcessor {
    async fn process(
        &self,
        call: PollProcessCall<'_>,
    ) -> Result<PollProcessed, PollProcessorError> {
        let logging = self
            .logging
            .lock()
            .map_err(|error| PollProcessorError {
                message: error.to_string(),
            })?
            .take()
            .ok_or_else(|| PollProcessorError {
                message: String::from("polling call already consumed"),
            })?;
        let data = transcode(call.data).map_err(|error| PollProcessorError {
            message: error.to_string(),
        })?;
        let response = respond(
            Arc::clone(&self.state),
            PreCallOutput { data, logging },
            self.context.clone(),
            self.client_model.clone(),
            self.counter.clone(),
        )
        .await;
        response_source(response)
    }
}

fn response_source(response: Response) -> Result<PollProcessed, PollProcessorError> {
    if !response.status().is_success() {
        return Err(PollProcessorError {
            message: format!("polling provider returned {}", response.status()),
        });
    }
    if response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_none_or(|value| !value.starts_with("text/event-stream"))
    {
        return Ok(PollProcessed::NonStreaming);
    }
    Ok(PollProcessed::Streaming(Box::new(Chunks(
        response.into_body().into_data_stream().boxed(),
    ))))
}

struct Chunks(BoxStream<'static, Result<bytes::Bytes, axum::Error>>);
#[async_trait]
impl PollChunkSource for Chunks {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, PollProcessorError> {
        self.0
            .next()
            .await
            .transpose()
            .map(|chunk| chunk.map(|bytes| bytes.to_vec()))
            .map_err(|error| PollProcessorError {
                message: error.to_string(),
            })
    }
}
