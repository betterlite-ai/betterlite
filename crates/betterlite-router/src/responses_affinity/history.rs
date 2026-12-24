use betterlite_core::api::response_id_traversal::record::Record;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_prompts::message_content::Message;

use crate::deployment_identity::spec::DeploymentSpec;
use crate::responses_affinity::error::error_type_name;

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
