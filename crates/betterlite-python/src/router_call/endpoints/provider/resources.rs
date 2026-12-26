use super::media;
use crate::embeddings::{
    call::{self, Entry},
    convert::{EmbeddingCallWire, EmbeddingSettingsWire},
    session::EmbeddingSession,
};
use crate::images::session::ImageSession;
use betterlite_models::call_helpers::headers::{HeaderSource, process_response_headers};
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::{Section as _, openai_credentials};
use betterlite_core::api::container_file_endpoints::call::DEFAULT_TIMEOUT_SECONDS;
use betterlite_core::api::response_synthetic_events::builder::build_unstamped_events;
use betterlite_core::api::responses_create::bridge::Created;
use betterlite_core::api::responses_stream_driver::source::PrefetchedSource;
use betterlite_core::api::responses_stream_driver::synthetic::CHUNK_SIZE;
use betterlite_openai::credentials::LiteLlmGlobals;
use betterlite_sdk::router_container::{
    client::ContainerClient,
    container_executors,
    sdk::ContainerSdk,
    stack::{Configs, NoCosts, SessionClock},
    transport::AsyncTransport,
};

use super::error::provider;
use super::{
    Answer, Executor, GenericError, GenericOutcome, Json, RequestMap, SessionState,
    batches::Batches,
    convert,
    error::{EndpointError, internal, status},
    files,
    relay::Relay,
};
use crate::moderation::{
    convert::{SettingsWire, TextCallWire},
    session::TextSession,
    text::{self, TextAnswer},
};
use crate::responses::{convert::CallPayload, dispatch, error::Failure};
use betterlite_openai::files::error::StatusError;

pub(super) struct Resources {
    text: TextSession,
    embeddings: EmbeddingSession,
    images: ImageSession,
    batches: Batches,
}

impl Resources {
    pub(super) fn build(settings: &str, state: &SessionState) -> Result<Self, GenericError> {
        let mut embeddings = EmbeddingSession::build(settings).map_err(internal)?;
        embeddings.client = state.client.clone();
        let mut text = TextSession::build(settings).map_err(internal)?;
        text.client = state.client.clone();
        text.executor.client = state.client.clone();
        let batches = Batches::build(settings, state)?;
        let images = ImageSession {
            environment: state.environment.clone(),
            client: state.client.clone(),
            redactor: state.redactor.clone(),
        };
        Ok(Self {
            text,
            embeddings,
            batches,
            images,
        })
    }

    pub(super) async fn invoke(
        &self,
        name: &str,
        args: RequestMap,
        state: &Arc<SessionState>,
    ) -> Answer {
        match name {
            "text_completion" | "atext_completion" => self.text(args).await,
            "responses" | "aresponses" => responses(state, args).await,
            "aimage_edit" => files::edit(state, &self.images, args).await,
            "acreate_file" => files::upload(state, args).await,
            "acreate_batch" | "aretrieve_batch" | "acancel_batch" | "alist_batches" => {
                self.batches.call(name, args).await
            }
            other => Err(GenericError::UnknownCallType(other.to_owned())),
        }
    }

    pub(super) async fn embedding(&self, name: &str, mut args: RequestMap) -> Answer {
        let mut headers: RequestMap = convert(
            &args
                .shift_remove("headers")
                .unwrap_or_else(|| Json::Object(RequestMap::new())),
        )?;
        if let Some(extra) = args.shift_remove("extra_headers") {
            let fields: RequestMap = convert(&extra)?;
            headers.extend(fields);
        }
        args.insert("headers".to_owned(), Json::Object(headers));
        let wire = EmbeddingCallWire {
            arguments: convert(&args)?,
            settings: EmbeddingSettingsWire::default(),
        };
        let entry = if name == "aembedding" {
            Entry::Async
        } else {
            Entry::Sync
        };
        let answer = call::call(&self.embeddings, wire, entry)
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

    async fn text(&self, mut args: RequestMap) -> Answer {
        if let Some(Json::Text(model)) = args.get("model")
            && !model.contains('/')
        {
            args.entry("custom_llm_provider".to_owned())
                .or_insert_with(|| Json::Text("openai".to_owned()));
        }
        let wire = TextCallWire {
            arguments: convert(&args)?,
            settings: SettingsWire::default(),
        };
        let answer = text::call(&self.text, wire)
            .await
            .map_err(|error| GenericError::from(*error.0))?;
        match answer {
            TextAnswer::Text { response } => Ok(GenericOutcome::Json(convert(&response)?)),
            TextAnswer::Chunks { chunks } => {
                let items = chunks
                    .into_iter()
                    .map(|text| Ok(text.into_bytes()))
                    .collect();
                let source = PrefetchedSource::new(items);
                Ok(GenericOutcome::Stream(Box::new(Relay::Events(Box::new(
                    source,
                )))))
            }
            TextAnswer::Chat { messages } => {
                let fields =
                    RequestMap::from([("router_chat_messages".to_owned(), Json::List(messages))]);
                Ok(GenericOutcome::Json(Json::Object(fields)))
            }
        }
    }
}

async fn responses(state: &Arc<SessionState>, args: RequestMap) -> Answer {
    let request = RequestMap::from([("request".to_owned(), Json::Object(args))]);
    let text = serde_json::to_string(&request).map_err(EndpointError::from)?;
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
        Created::Live(live) => Ok(GenericOutcome::Stream(Box::new(Relay::Events(live.source)))),
        Created::Synthetic(mut answer) => {
            let events =
                build_unstamped_events(&mut answer.response, CHUNK_SIZE).map_err(internal)?;
            let mut items = Vec::with_capacity(events.len());
            for event in events {
                items.push(Ok(serde_json::to_vec(&event).map_err(EndpointError::from)?));
            }
            let source = PrefetchedSource::new(items);
            Ok(GenericOutcome::Stream(Box::new(Relay::Events(Box::new(
                source,
            )))))
        }
        Created::Chat(_) => Err(status(
            Some(500),
            String::from("expected a responses result"),
        )),
    }
}

pub(super) fn containers(state: &SessionState) -> Result<Vec<(String, Executor)>, GenericError> {
    let settings = openai_credentials::Raw::default()
        .convert(&state.environment)
        .map_err(internal)?;
    let globals = LiteLlmGlobals {
        api_key: state.globals.api_key.clone(),
        api_base: state.globals.api_base.clone(),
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
    Ok(container_executors(&sdk))
}

pub(super) const ENDPOINTS: &[&str] = &[
    "text_completion",
    "atext_completion",
    "embedding",
    "aembedding",
    "image_generation",
    "aimage_generation",
    "moderation",
    "aimage_edit",
    "aresponses",
    "responses",
    "aretrieve_batch",
    "acreate_batch",
    "acancel_batch",
    "alist_batches",
    "acreate_file",
    "avector_store_create",
    "avector_store_search",
    "vector_store_search",
];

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
        GenericError::from(provider(details, &create.model, &state.redactor))
    } else {
        let payload = error.payload(&state.redactor);
        status(payload.status_code, payload.message)
    }
}
