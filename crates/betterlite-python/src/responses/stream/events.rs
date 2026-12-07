mod failure;

use std::str::from_utf8;

use betterlite_core::api::response_id_traversal::container::encode_container_id;
use betterlite_core::api::response_id_traversal::metadata::AffinityMetadata;
use betterlite_core::api::response_id_traversal::record::Record;
use betterlite_core::api::response_id_traversal::response_id::rewrite_value;
use betterlite_core::api::responses_create_http::service::StreamSetup;
use betterlite_core::api::responses_stream_driver::source::{PayloadSource, SourceFailure};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_redact::secret::Redactor;
use indexmap::IndexMap;
use rust_decimal::prelude::ToPrimitive as _;
use serde_json::Number;

use self::failure::{ended_early, event_failure, transport_failure};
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
    rates: Option<TokenRates>,
    terminal: bool,
    generated: String,
    progress: Progress,
}

// The model's per-token prices, kept in f64 because LiteLLM adds them as floats and the sum must match.
struct TokenRates {
    input: f64,
    output: f64,
}

// What the early-end and transport failures read: whether anything was handed out and whether the body started
#[derive(Default)]
struct Progress {
    yielded_first: bool,
    output_started: bool,
}

impl StreamState {
    #[cfg_attr(test, mutants::skip)]
    pub(super) fn new(
        setup: StreamSetup,
        source: Box<dyn PayloadSource>,
        metadata: AffinityMetadata,
        redactor: Redactor,
        catalog: &ModelCatalog,
    ) -> Self {
        let rates = token_rates(catalog, &setup.model);
        Self {
            source,
            setup,
            metadata,
            redactor,
            rates,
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
                return ended_early(self);
            };
            let payload = match item {
                Ok(payload) => payload,
                Err(SourceFailure::Transport(_)) if self.terminal => return Ok(None),
                Err(SourceFailure::Transport(failure)) => {
                    return Err(transport_failure(self, &failure.message));
                }
                Err(SourceFailure::Decode(message)) => {
                    return Err(transport_failure(self, &message));
                }
            };
            if payload.is_empty() {
                continue;
            }
            if payload.as_slice() == DONE {
                return ended_early(self);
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
            return Err(event_failure(self, &value, &kind));
        }
        if matches!(kind.as_str(), "response.completed" | "response.incomplete") {
            self.stamp_cost(&mut value);
        }
        self.note_event(&kind);
        serde_json::to_string(&value).map(Some).map_err(|source| {
            ErrorPayload::from_message("APIError", source.to_string(), 500, "", "")
        })
    }

    // LiteLLM bills the terminal response and stamps the cost onto its usage (streaming_iterator.py L1582-L1598)
    #[cfg_attr(test, mutants::skip)]
    fn stamp_cost(&self, value: &mut Json) {
        let Some(rates) = self.rates.as_ref() else {
            return;
        };
        let Json::Object(fields) = value else {
            return;
        };
        let Some(Json::Object(response)) = fields.get_mut("response") else {
            return;
        };
        let Some(Json::Object(usage)) = response.get_mut("usage") else {
            return;
        };
        if matches!(usage.get("cost"), Some(Json::Number(_))) {
            return;
        }
        let (Some(input_tokens), Some(output_tokens)) = (
            token_count(usage, "input_tokens"),
            token_count(usage, "output_tokens"),
        ) else {
            return;
        };
        #[expect(
            clippy::float_arithmetic,
            reason = "LiteLLM bills the two float token products and the sum must round the same way"
        )]
        #[expect(
            clippy::suboptimal_flops,
            reason = "LiteLLM rounds each product before adding them, and a fused multiply-add can round differently"
        )]
        let cost = input_tokens * rates.input + output_tokens * rates.output;
        if cost <= 0.0_f64 {
            return;
        }
        let Some(number) = Number::from_f64(cost) else {
            return;
        };
        usage.insert(String::from("cost"), Json::Number(number));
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
}

// LiteLLM prices a model from its cost map entry, which carries the input and output token rates.
#[cfg_attr(test, mutants::skip)]
fn token_rates(catalog: &ModelCatalog, model: &str) -> Option<TokenRates> {
    let canonical = catalog.lookup.get(model)?;
    let entry = catalog.entries.get(canonical.as_ref())?;
    let input = entry.prices.values.input.input_token?.to_f64()?;
    let output = entry.prices.values.output.output_token?.to_f64()?;
    Some(TokenRates { input, output })
}

#[cfg_attr(test, mutants::skip)]
fn token_count(usage: &IndexMap<String, Json>, key: &str) -> Option<f64> {
    match usage.get(key) {
        Some(Json::Number(number)) => number.as_f64(),
        Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

#[cfg_attr(test, mutants::skip)]
fn annotations_of(part: &mut Json) -> Option<&mut Json> {
    match part {
        Json::Object(fields) => fields.get_mut("annotations"),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => None,
    }
}
