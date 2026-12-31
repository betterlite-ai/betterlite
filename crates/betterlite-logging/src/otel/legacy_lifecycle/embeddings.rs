use std::sync::{Mutex, PoisonError};
use std::thread::{ThreadId, current};

use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::Number;

use super::state::MAX_TRACKED_REQUESTS;
use crate::callback_logger::hook_call::LoggingHookCall;
use crate::fields::payload::StandardLoggingPayload;
use crate::logging_success::payload_state::STANDARD_LOGGING_OBJECT;
use crate::payload::response::{object_field, object_or_empty};
use crate::spend_bodies::redaction::text_object;
use crate::spend_metadata::as_text;

mod tests;

// Weave serializes the whole response, so only project the public EmbeddingResponse fields.
#[derive(Serialize)]
pub(super) struct Embedding<'response> {
    model: Option<String>,
    usage: Json,
    object: &'static str,
    data: &'response [Json],
}

impl<'response> Embedding<'response> {
    pub(super) fn visible(result: &'response Json) -> Option<Self> {
        let mut response = Self::from_result(result)?;
        if let Some(Json::List(data)) = object_field(result, "data") {
            response.data = data;
        }
        Some(response)
    }

    pub(super) fn from_result(result: &Json) -> Option<Self> {
        let Json::Object(fields) = result else {
            return None;
        };
        if !fields.contains_key("data") {
            return None;
        }
        Some(Self {
            model: fields.get("model").and_then(as_text).map(str::to_owned),
            usage: fields.get("usage").cloned().unwrap_or(Json::Null),
            object: "list",
            data: &[],
        })
    }

    // Direct event callers may have only the stored marker and the standard payload's totals.
    pub(super) fn from_payload(payload: &StandardLoggingPayload) -> Self {
        let mut totals = object_or_empty(payload.metadata.usage_object.as_ref());
        for (name, count) in [
            ("prompt_tokens", payload.prompt_tokens),
            ("completion_tokens", payload.completion_tokens),
            ("total_tokens", payload.total_tokens),
        ] {
            totals
                .entry(name.to_owned())
                .or_insert_with(|| Json::Number(Number::from(count)));
        }
        Self {
            model: Some(payload.model.clone()),
            usage: Json::Object(totals),
            object: "list",
            data: &[],
        }
    }
}

// Sync hooks and delivery run on the same thread, but only the hook receives the typed result.
#[derive(Default)]
pub(super) struct SyncEmbeddings {
    pending: Mutex<IndexMap<(ThreadId, String), Embedding<'static>>>,
}

impl SyncEmbeddings {
    pub(super) fn remember(&self, call: &LoggingHookCall<'_>) {
        let Some(Json::Object(stored)) = call.kwargs.get(STANDARD_LOGGING_OBJECT) else {
            return;
        };
        let Some(id) = stored
            .get("litellm_call_id")
            .and_then(as_text)
            .or_else(|| stored.get("id").and_then(as_text))
        else {
            return;
        };
        let key = (current().id(), id.to_owned());
        let projection = if stored
            .get("response")
            .is_none_or(|value| *value == text_object() || *value == Json::Null)
        {
            Embedding::from_result(call.result)
        } else {
            None
        };
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        drop(pending.swap_remove(&key));
        let Some(embedding) = projection else {
            return;
        };
        // A later hook can abort delivery, so bound entries that are never collected.
        if pending.len() >= MAX_TRACKED_REQUESTS {
            drop(pending.shift_remove_index(0));
        }
        pending.insert(key, embedding);
    }

    pub(super) fn take(&self, payload: &StandardLoggingPayload) -> Option<Embedding<'static>> {
        let id = payload.litellm_call_id.as_ref().unwrap_or(&payload.id);
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .swap_remove(&(current().id(), id.clone()))
    }
}
