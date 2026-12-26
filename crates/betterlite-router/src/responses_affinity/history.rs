use betterlite_core::api::response_id_traversal::record::Record;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_prompts::message_content::Message;

use crate::deployment_identity::spec::DeploymentSpec;
use crate::responses_affinity::error::error_type_name;

const INPUT: &str = "input";
const MESSAGES: &str = "messages";
const METADATA: &str = "litellm_metadata";
const PINNED: &str = "_encrypted_content_affinity_pinned";

// request_kwargs["litellm_metadata"] the way Python sees it: absent, assignable, or a value it cannot assign into.
pub enum MetadataSlot<'metadata> {
    Absent,
    Object(&'metadata mut JsonObject),
    NotAnObject { python_type: &'static str },
}

// The request state the check rewrites in place, so the router's fallback snapshot replays the stripped history.
pub struct History<'request> {
    // request_kwargs["input"], parsed once so the marker scan and the in-place strip share one tree
    pub input: Option<&'request mut Record>,
    // the messages argument
    pub messages: Option<&'request mut Vec<Message>>,
    // request_kwargs["messages"]
    pub request_messages: Option<&'request mut Vec<Message>>,
    pub metadata: MetadataSlot<'request>,
    // request_kwargs["_encrypted_content_affinity_pinned"]
    pub pinned: &'request mut bool,
}

impl History<'_> {
    // `messages or request_kwargs.get("messages")`: an explicit non-empty list wins, and an empty one falls back.
    #[must_use]
    pub fn effective_messages(&self) -> Option<&[Message]> {
        match self.messages.as_deref() {
            Some(messages) if !messages.is_empty() => Some(messages.as_slice()),
            Some(_) | None => self.request_messages.as_deref().map(Vec::as_slice),
        }
    }

    pub fn effective_messages_mut(&mut self) -> Option<&mut Vec<Message>> {
        match self.messages.as_deref_mut() {
            Some(messages) if !messages.is_empty() => Some(messages),
            Some(_) | None => self.request_messages.as_deref_mut(),
        }
    }
}

// The filter's arguments: the requested group, the already-authorized healthy pool it narrows, and the history it may strip.
pub struct FilterRequest<'request> {
    pub model: &'request str,
    pub deployments: &'request [DeploymentSpec],
    pub history: History<'request>,
}

// The parts of one request the check rewrites, owned so a route can lend them to the filter behind a lock.
#[derive(Clone)]
pub struct AffinityRequest {
    // request_kwargs["input"], parsed once so the marker scan and the strip share one tree
    pub input: Option<Record>,
    // the messages argument
    pub messages: Option<Vec<Message>>,
    // request_kwargs["messages"]
    pub request_messages: Option<Vec<Message>>,
    // request_kwargs["litellm_metadata"] as the caller sent it, which may be no object at all
    pub metadata: Option<Json>,
    // request_kwargs["_encrypted_content_affinity_pinned"]
    pub pinned: bool,
}

impl AffinityRequest {
    // request_kwargs as async_filter_deployments reads it, beside the messages argument the route was called with
    #[must_use]
    pub fn from_request(request: &JsonObject, messages: Option<&Json>) -> Self {
        Self {
            input: request.get(INPUT).cloned().map(Record::from_json),
            messages: typed_messages(messages),
            request_messages: typed_messages(request.get(MESSAGES)),
            metadata: request.get(METADATA).cloned(),
            pinned: matches!(request.get(PINNED), Some(Json::Bool(true))),
        }
    }

    // The request keys the filter rewrote since `before`; a stripped messages argument lands under messages, the list callers lend it from
    pub fn edits(self, before: &Self) -> Result<JsonObject, serde_json::Error> {
        let mut edits = JsonObject::new();
        if self.input != before.input
            && let Some(input) = self.input
        {
            edits.insert(INPUT.to_owned(), input.into_json());
        }
        let lists = [
            (self.request_messages, &before.request_messages),
            (self.messages, &before.messages),
        ];
        for (after, earlier) in lists {
            if after != *earlier
                && let Some(messages) = after
            {
                let wire = serde_json::to_value(messages)?;
                edits.insert(MESSAGES.to_owned(), serde_json::from_value(wire)?);
            }
        }
        if self.metadata != before.metadata
            && let Some(metadata) = self.metadata
        {
            edits.insert(METADATA.to_owned(), metadata);
        }
        if self.pinned {
            edits.insert(PINNED.to_owned(), Json::Bool(true));
        }
        Ok(edits)
    }

    // The borrowed view the filter edits, so every edit lands in these owned parts.
    pub fn history(&mut self) -> History<'_> {
        let metadata = match self.metadata.as_mut() {
            None => MetadataSlot::Absent,
            Some(Json::Object(fields)) => MetadataSlot::Object(fields),
            Some(value) => MetadataSlot::NotAnObject {
                python_type: error_type_name(value),
            },
        };
        History {
            input: self.input.as_mut(),
            messages: self.messages.as_mut(),
            request_messages: self.request_messages.as_mut(),
            metadata,
            pinned: &mut self.pinned,
        }
    }
}

// The affinity check and the pre-routing strategies only isinstance-probe the messages and never raise on them, so a value that is no message list reads as absent
#[must_use]
pub fn typed_messages(value: Option<&Json>) -> Option<Vec<Message>> {
    match value {
        None | Some(Json::Null) => None,
        Some(listed) => serde_json::to_value(listed)
            .and_then(serde_json::from_value)
            .ok(),
    }
}
