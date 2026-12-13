use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::SystemTime;

use super::answer::AnswerRequest;
use super::handler::CreateState;
use crate::auth::auth_identity::AuthContext;
use crate::cache_settings_read::route::stored_cipher;
use crate::state::ServerState;
use axum::http::HeaderMap;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::api::response_synthetic_events::{
    // ast-grep-ignore: no-long-names - reuse the B915 builder under a short alias
    builder::build_synthetic_response_events as synthetic_events,
    error::SyntheticEventsError,
};
use betterlite_core::api::responses_create_http::service::{CreateLive, CreateSynthetic};
use betterlite_core::api::responses_id_security::{
    ResponsesIdSecurity, error::ResponsesIdSecurityError,
};
use betterlite_core::api::responses_stream_driver::source::PrefetchedSource;
use betterlite_core::api::responses_stream_driver::source::SourceFailure;
use betterlite_core::api::responses_stream_errors::ResponsesStreamErrorState;
use betterlite_core::api::responses_stream_errors::failure::{
    FailureCause, FailureKind as CauseKind,
};
use betterlite_models::decisions::Json;
use betterlite_openai::api::responses_event_records::records::{
    GenericEvent, ResponsesAPIStreamingResponse,
};
use betterlite_openai::response_events::event_decode::{
    DecodedStreamResponse, EventClass, KnownClass, ResponseEventDecodeError, decode_response_event,
};
use betterlite_openai::xai_responses::restate_stream_event;
use betterlite_secrets::secret_codec::{NonceSource, diagnostics::SecretDiagnostics};
use betterlite_tokenizer::count::Counter;
use futures_util::{StreamExt as _, stream::BoxStream};
use indexmap::IndexMap;
use uuid::Uuid;

mod cost;
mod estimate;
mod state;
use self::cost::StreamCost;
use self::state::stream_state;

use crate::data_generator_select::GeneratorInput;
use crate::first_byte_sse::ProducedResponse;
use crate::messages_first_chunk::answer::first_chunk_answer;
use crate::shared_stream::call::StreamAbort;
use crate::shared_stream::sse::Emitted;
use crate::sse_data_generator::types::{
    CleanupOutcome, ErrorStateSource, FailureKind, FailureParam, FailureType, StreamCleanup,
    StreamErrorState, StreamFailure, StreamSource,
};
use crate::stream_chunks::{ChunkKind, StreamChunk, StreamItem};

const CLIENT_MODEL_KEY: &str = "_litellm_client_requested_model";

pub(crate) struct StreamState;

impl ErrorStateSource for StreamState {
    fn new_state(&self) -> Box<dyn StreamErrorState + Send> {
        Box::new(FailureState(ResponsesStreamErrorState::new(
            Arc::new(SystemTime::now),
            Arc::new(Uuid::new_v4),
            None,
        )))
    }
}

impl StreamCleanup<()> for StreamState {
    fn finalize(&self, _outcome: CleanupOutcome<()>) {}
}

struct FailureState(ResponsesStreamErrorState);

impl StreamErrorState for FailureState {
    fn observe_chunk(&mut self, item: &StreamItem) {
        if let StreamItem::Chunk(chunk) = item
            && let Err(error) = self.0.observe_chunk(&Json::Object(chunk.body.clone()))
        {
            tracing::warn!(%error, "invalid Responses stream identity");
        }
    }
    fn mark_emitted(&mut self, frame: String) -> String {
        self.0.mark_emitted(frame)
    }
    fn format_failure(&mut self, failure: &StreamFailure) -> Option<String> {
        self.0.format_failure(&FailureCause {
            kind: CauseKind::Plain,
            text: failure.message.clone(),
            message: None,
            error_type: None,
            code: None,
            status_code: failure
                .status_code
                .map(|status| Json::Number(serde_json::Number::from(status))),
            body: failure.body.as_deref().cloned(),
            original_exception: None,
        })
    }
}

pub(super) async fn answer(
    live: CreateLive,
    state: &CreateState,
    request: &AnswerRequest<'_>,
) -> ProducedResponse {
    let server = Arc::clone(&state.server);
    let context = request.context.cloned();
    let counter = request.counter.cloned();
    let items = events(live, server, context, counter);
    let mut request_data: BTreeMap<String, JsonValue> = request
        .request_data
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    // the streaming iterator's model restamp reads the pre-alias client model from here
    if let Some(model) = request.client_model.filter(|model| !model.is_empty()) {
        request_data.insert(
            CLIENT_MODEL_KEY.to_owned(),
            JsonValue::String(model.to_owned()),
        );
    }
    let emitted = state
        .generator
        .generate(GeneratorInput {
            response: StreamSource {
                items,
                hidden: IndexMap::new(),
                snapshot: None,
            },
            key: (),
            request_data,
            request: None,
            responses_stream_errors: true,
        })
        .map(|item| {
            item.map(Emitted::Frame).map_err(|error| StreamAbort {
                status: 500,
                detail: error.to_string(),
            })
        })
        .boxed();
    first_chunk_answer(emitted, HeaderMap::new(), None, false).await
}

fn events(
    live: CreateLive,
    server: Arc<ServerState>,
    context: Option<AuthContext>,
    counter: Option<Arc<Counter>>,
) -> BoxStream<'static, Result<StreamItem, StreamFailure>> {
    let setup = live.setup;
    let cost = StreamCost::new(&server, &setup, counter);
    let mut source = live.source;
    async_stream::stream! {
        let mut state = stream_state(&setup);
        let failure = |message| StreamFailure {
            message, error_type: FailureType::Missing, param: FailureParam::Null,
            status_code: Some(500), code: None, body: None, kind: FailureKind::Other,
        };
        let cipher = stored_cipher(server.config.general_settings.cipher.clone());
        let policy = ResponsesIdSecurity { settings: &server.config.sections.responses_id_security, cipher: &cipher, limits: ApiLimits::default() };
        let mut rewritten = BTreeMap::new();
        let mut terminal = false;
        while let Some(payload) = source.next_payload().await {
            let bytes = match payload {
                Ok(bytes) => bytes,
                Err(error) => { yield Err(failure(match error { SourceFailure::Decode(text) => text, SourceFailure::Transport(transport) => transport.message })); return; }
            };
            if bytes == b"[DONE]" { break; }
            match event(&bytes, &policy, context.as_ref(), &mut rewritten) {
                Ok(mut body) => {
                    let event_terminal = matches!(body.get("type"), Some(Json::Text(kind)) if matches!(kind.as_str(), "response.completed" | "response.failed" | "response.incomplete"));
                    terminal |= event_terminal;
                    if let Err(error) = restate_stream_event(&setup.custom_llm_provider, event_terminal, &mut body) {
                        yield Err(failure(error.to_string()));
                        return;
                    }
                    cost.stamp(&mut body, &mut state).await;
                    yield Ok(StreamItem::Chunk(StreamChunk { body, kind: ChunkKind::Event, hidden: IndexMap::new() }));
                }
                Err(error) => { yield Err(failure(error.to_string())); return; }
            }
        }
        if !terminal { yield Err(failure(String::from("Responses stream ended before a terminal event"))); }
    }.boxed()
}

#[derive(Debug, thiserror::Error)]
enum EventError {
    #[error(transparent)]
    Decode(#[from] ResponseEventDecodeError),
    #[error(transparent)]
    Rewrite(#[from] ResponseRewriteError),
    #[error(transparent)]
    Security(#[from] ResponsesIdSecurityError),
    #[error(transparent)]
    Raw(#[from] serde_json::Error),
}

fn event<N, D>(
    bytes: &[u8],
    policy: &ResponsesIdSecurity<'_, N, D>,
    context: Option<&AuthContext>,
    rewritten: &mut BTreeMap<String, String>,
) -> Result<IndexMap<String, Json>, EventError>
where
    N: NonceSource,
    D: SecretDiagnostics,
{
    let decoded = decode_response_event(bytes)?;
    let error_event = decoded.class() == EventClass::Known(KnownClass::Error);
    // LiteLLM re-serializes a provider event without the fields it never set; only the error code is coalesced.
    let mut body = match decoded {
        DecodedStreamResponse::Known { record, .. } if error_event => transcode(&record)?,
        DecodedStreamResponse::Known { .. } => {
            serde_json::from_slice::<IndexMap<String, Json>>(bytes)?
        }
        DecodedStreamResponse::Generic(record) => transcode(&record)?,
        DecodedStreamResponse::Lax { fields, .. } => fields,
    };
    if let Some(auth) = context {
        let kind = match body.shift_remove("type") {
            Some(Json::Text(name)) => name,
            None
            | Some(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_),
            ) => String::new(),
        };
        let mut record = ResponsesAPIStreamingResponse::Generic(GenericEvent {
            r#type: kind,
            extra: body.into_iter().collect(),
        });
        policy.rewrite_stream_chunk(
            Some("/v1/responses"),
            &mut record,
            &auth.principal,
            rewritten,
        )?;
        body = transcode(&record)?;
    }
    Ok(body)
}

pub(super) async fn synthetic(
    mut value: CreateSynthetic,
) -> Result<CreateLive, SyntheticEventsError> {
    let events = synthetic_events(&mut value.response, None::<&StreamCost>, 5).await?;
    let items = events
        .iter()
        .map(|event| {
            serde_json::to_vec(event).map_err(|error| SourceFailure::Decode(error.to_string()))
        })
        .collect();
    Ok(CreateLive {
        setup: value.setup,
        source: Box::new(PrefetchedSource::new(items)),
    })
}

#[cfg(test)]
mod xai_usage {
    use super::{IndexMap, Json, restate_stream_event};

    fn event(kind: &str) -> IndexMap<String, Json> {
        let text = format!(
            r#"{{"type":"{kind}","response":{{"id":"resp-1","created_at":7,"output":[],"usage":{{"input_tokens":1,"output_tokens":2,"total_tokens":3,"cost_in_usd_ticks":5000000000}}}}}}"#
        );
        serde_json::from_str(&text).unwrap()
    }

    fn cost(body: &IndexMap<String, Json>) -> Option<f64> {
        serde_json::to_value(body).unwrap()["response"]["usage"]["cost"].as_f64()
    }

    #[test]
    fn only_xai_terminal_events_restate_the_reported_ticks() {
        for (provider, terminal, kind, expected) in [
            ("xai", true, "response.completed", Some(0.5_f64)),
            ("xai", true, "response.incomplete", Some(0.5_f64)),
            ("xai", true, "response.failed", Some(0.5_f64)),
            ("xai", false, "response.created", None),
            ("openai", true, "response.completed", None),
        ] {
            let mut body = event(kind);
            restate_stream_event(provider, terminal, &mut body).unwrap();
            assert_eq!(cost(&body), expected, "{provider} {kind}");
        }
        let mut lax = serde_json::from_str::<IndexMap<String, Json>>(
            r#"{"type":"response.completed","response":{"usage":{"cost_in_usd_ticks":5000000000}}}"#,
        )
        .unwrap();
        restate_stream_event("xai", true, &mut lax).unwrap();
        assert_eq!(cost(&lax), None);
    }
}
