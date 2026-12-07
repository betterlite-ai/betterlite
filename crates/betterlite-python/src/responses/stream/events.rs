use std::str::from_utf8;

use betterlite_core::api::decisions_send::error::visible_message;
use betterlite_core::api::response_id_traversal::container::encode_container_id;
use betterlite_core::api::response_id_traversal::metadata::AffinityMetadata;
use betterlite_core::api::response_id_traversal::record::Record;
use betterlite_core::api::response_id_traversal::response_id::rewrite_value;
use betterlite_core::api::responses_create_http::service::StreamSetup;
use betterlite_core::api::responses_stream_driver::source::{PayloadSource, SourceFailure};
use betterlite_core::api::responses_stream_primitives::error_fields::StreamErrorObject;
use betterlite_core::api::responses_stream_primitives::failure::{
    map_stream_error_to_exception, mid_stream_fallback_eligible,
};
use betterlite_error::error::details::{MidStreamFallbackDetails, MidStreamStatus};
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_models::decisions::Json;
use betterlite_redact::secret::Redactor;
use indexmap::IndexMap;

use super::super::convert::{ErrorPayload, event_kind};

const DONE: &[u8] = b"[DONE]";
// LiteLLM's PRE_OUTPUT_LIFECYCLE_EVENT_TYPES: the events before a response body starts.
const PRE_OUTPUT: [&str; 3] = [
    "response.created",
    "response.in_progress",
    "response.queued",
];

pub(super) struct StreamState {
    source: Box<dyn PayloadSource>,
    setup: StreamSetup,
    metadata: AffinityMetadata,
    redactor: Redactor,
    terminal: bool,
    generated: String,
    progress: Progress,
}

// What the early-end and transport failures read: whether anything was handed out and whether the body started
#[derive(Default)]
struct Progress {
    yielded_first: bool,
    output_started: bool,
}

impl StreamState {
    pub(super) fn new(
        setup: StreamSetup,
        source: Box<dyn PayloadSource>,
        metadata: AffinityMetadata,
        redactor: Redactor,
    ) -> Self {
        Self {
            source,
            setup,
            metadata,
            redactor,
            terminal: false,
            generated: String::new(),
            progress: Progress::default(),
        }
    }

    // LiteLLM's _process_chunk and __next__ over the SSE payloads the create call hands over
    #[cfg_attr(test, mutants::skip)]
    pub(super) async fn next_event(&mut self) -> Result<Option<String>, ErrorPayload> {
        loop {
            let Some(item) = self.source.next_payload().await else {
                return self.ended_early();
            };
            let payload = match item {
                Ok(payload) => payload,
                Err(SourceFailure::Transport(_)) if self.terminal => return Ok(None),
                Err(SourceFailure::Transport(failure)) => {
                    return Err(self.transport_failure(&failure.message));
                }
                Err(SourceFailure::Decode(message)) => {
                    return Err(self.transport_failure(&message));
                }
            };
            if payload.is_empty() {
                continue;
            }
            if payload.as_slice() == DONE {
                return self.ended_early();
            }
            let Ok(text) = from_utf8(&payload) else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<Json>(text) else {
                continue;
            };
            if matches!(value, Json::Object(_)) {
                return self.handle_event(value);
            }
        }
    }

    // One event: rewrite the container ids, remember what it says, and hand its JSON out
    #[cfg_attr(test, mutants::skip)]
    fn handle_event(&mut self, mut value: Json) -> Result<Option<String>, ErrorPayload> {
        let kind = event_kind(&value);
        self.rewrite(&mut value, &kind)?;
        if kind == "response.output_text.delta"
            && let Json::Object(fields) = &value
            && let Some(Json::Text(delta)) = fields.get("delta")
        {
            self.generated.push_str(delta);
        }
        let failed = matches!(kind.as_str(), "error" | "response.failed");
        if matches!(
            kind.as_str(),
            "response.completed" | "response.incomplete" | "response.failed"
        ) {
            self.terminal = true;
        }
        if failed {
            return Err(self.failure(&value, &kind));
        }
        self.note_event(&kind);
        serde_json::to_string(&value).map(Some).map_err(|source| {
            ErrorPayload::from_message("APIError", source.to_string(), 500, "", "")
        })
    }

    // the nested response gets LiteLLM's managed-id rewrite, and the event's container ids its envelope
    #[cfg_attr(test, mutants::skip)]
    fn rewrite(&self, value: &mut Json, kind: &str) -> Result<(), ErrorPayload> {
        let provider = Some(self.setup.custom_llm_provider.as_str());
        let Json::Object(fields) = value else {
            return Ok(());
        };
        if let Some(response) = fields.get_mut("response") {
            rewrite_value(response, provider, &self.metadata).map_err(|error| {
                ErrorPayload::from_message("APIError", error.to_string(), 500, "", "")
            })?;
        }
        let field = match kind {
            "response.output_item.added" | "response.output_item.done" => "item",
            "response.output_text.annotation.added" => "annotation",
            // the part's annotations carry the container ids, not the part itself
            "response.content_part.done" => {
                if let Some(Json::List(items)) = fields.get_mut("part").and_then(annotations_of) {
                    self.encode_items(items, provider);
                }
                return Ok(());
            }
            _ => return Ok(()),
        };
        let Some(target) = fields.get_mut(field) else {
            return Ok(());
        };
        let mut record = Record::from_json(target.clone());
        self.encode(&mut record, provider);
        *target = record.into_json();
        Ok(())
    }

    #[cfg_attr(test, mutants::skip)]
    fn encode_items(&self, items: &mut [Json], provider: Option<&str>) {
        for item in items {
            let mut record = Record::from_json(item.clone());
            self.encode(&mut record, provider);
            *item = record.into_json();
        }
    }

    #[cfg_attr(test, mutants::skip)]
    fn encode(&self, record: &mut Record, provider: Option<&str>) {
        encode_container_id(
            record,
            provider,
            self.metadata
                .model_info
                .as_ref()
                .and_then(|info| info.id.as_deref()),
        );
    }

    #[cfg_attr(test, mutants::skip)]
    fn note_event(&mut self, kind: &str) {
        self.progress.yielded_first = true;
        if !PRE_OUTPUT.contains(&kind) {
            self.progress.output_started = true;
        }
    }

    // the error and response.failed events become the exception LiteLLM maps them to
    #[cfg_attr(test, mutants::skip)]
    fn failure(&self, value: &Json, kind: &str) -> ErrorPayload {
        let fields = match value {
            Json::Object(fields) => Some(fields),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => None,
        };
        let error = match kind {
            "error" => fields.and_then(|map| object(map.get("error"))),
            "response.failed" => fields
                .and_then(|map| object(map.get("response")))
                .and_then(|response| object(response.get("error"))),
            _ => None,
        };
        let mapping = error.cloned().unwrap_or_default();
        let class = map_stream_error_to_exception(
            StreamErrorObject::Mapping(&mapping),
            &self.setup.model,
            &self.setup.custom_llm_provider,
            &self.redactor,
        );
        self.payload(&class)
    }

    // a stream that ends without a terminal event raises, or falls back before any output started
    #[cfg_attr(test, mutants::skip)]
    fn ended_early(&self) -> Result<Option<String>, ErrorPayload> {
        if self.terminal {
            return Ok(None);
        }
        let provider = if self.setup.custom_llm_provider.is_empty() {
            "provider"
        } else {
            &self.setup.custom_llm_provider
        };
        let message = format!(
            "{provider} closed the responses stream before any terminal event (response.completed, response.incomplete or response.failed)"
        );
        let class = ErrorClass::ApiConnection(Box::new(self.context(message)));
        if self.progress.output_started {
            return Err(ErrorPayload::from_class(&class, &self.setup));
        }
        let fallback = self.fallback(&class, 500, String::new());
        Err(ErrorPayload::from_class(&fallback, &self.setup))
    }

    #[cfg_attr(test, mutants::skip)]
    fn transport_failure(&self, message: &str) -> ErrorPayload {
        let class = ErrorClass::ApiConnection(Box::new(self.context(message.to_owned())));
        if self.progress.output_started {
            return ErrorPayload::from_class(&class, &self.setup);
        }
        let fallback = self.fallback(&class, 503, String::new());
        ErrorPayload::from_class(&fallback, &self.setup)
    }

    // LiteLLM wraps an error event in MidStreamFallbackError when the class is fallback eligible
    #[cfg_attr(test, mutants::skip)]
    fn payload(&self, class: &ErrorClass) -> ErrorPayload {
        if !mid_stream_fallback_eligible(class, Some(class.metadata().status_code)) {
            return ErrorPayload::from_class(class, &self.setup);
        }
        let fallback = self.fallback(class, class.metadata().status_code, self.generated.clone());
        ErrorPayload::from_class(&fallback, &self.setup)
    }

    // MidStreamFallbackError: str(original), the original's status, and the content yielded so far
    #[cfg_attr(test, mutants::skip)]
    fn fallback(&self, original: &ErrorClass, status: u16, generated: String) -> ErrorClass {
        ErrorClass::MidStreamFallback(Box::new(MidStreamFallbackDetails {
            context: self.context(visible_message(original)),
            original_status: MidStreamStatus(status),
            generated_content: generated,
            is_pre_first_chunk: !self.progress.yielded_first,
        }))
    }

    #[cfg_attr(test, mutants::skip)]
    fn context(&self, message: String) -> ErrorContext {
        ErrorContext {
            message,
            model: Some(self.setup.model.clone()),
            provider: Some(self.setup.custom_llm_provider.clone()),
            max_retries: None,
            num_retries: None,
            body_type: None,
            body_param: None,
            body_code: None,
        }
    }
}

#[cfg_attr(test, mutants::skip)]
fn annotations_of(part: &mut Json) -> Option<&mut Json> {
    match part {
        Json::Object(fields) => fields.get_mut("annotations"),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => None,
    }
}

#[cfg_attr(test, mutants::skip)]
const fn object(value: Option<&Json>) -> Option<&IndexMap<String, Json>> {
    match value {
        Some(Json::Object(fields)) => Some(fields),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => None,
    }
}
