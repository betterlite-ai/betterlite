use std::time::SystemTime;

use betterlite_logging::logging_privacy::CallbackMetadataError;
use betterlite_logging::logging_privacy::internal::{Forwarding, Origin, forward};
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use thiserror::Error;

use crate::classifier_verdict::call::{
    RequestKwargs, effective_logging_off, parent_session_kwargs,
};
use crate::classifier_verdict::error::ClassifierVerdictError;
use crate::llm_classifier::call::{CLASSIFIER_CALL_ORIGIN, INTERNAL_CALL_ORIGIN_KEY};

use super::transport::JevHttpReply;
use super::wire::{JevSystemOneRequest, JevUsage};

// _log_response's one attribution record, built from the response body and the parent request
#[derive(Debug, Clone)]
pub struct JevLogRecord {
    pub model: String,
    pub message_content: String,
    pub call_type: &'static str,
    pub function_id: &'static str,
    pub trace_id: Option<String>,
    pub session_id: Option<String>,
    pub turn_off_message_logging: Option<bool>,
    pub metadata: RequestKwargs,
    pub user: Option<String>,
    pub request_body_model: String,
    pub url_route: String,
    pub custom_llm_provider: &'static str,
    pub response_model: Option<String>,
    // the parsed JSON object the typesafe normalizer reads the usage and model from
    pub response_body: IndexMap<String, Json>,
    pub status: u16,
    pub started_at: SystemTime,
    pub finished_at: SystemTime,
}

// the logging seam B247/B250 implement; a failure here must never replace the provider verdict
pub trait JevResponseObserver: Send + Sync {
    fn observe(&self, record: &JevLogRecord) -> Result<(), JevLogError>;
}

#[derive(Debug, Error)]
pub enum JevLogError {
    #[error("the Jev response is not a JSON object")]
    Body,
    #[error("the Jev response usage is not valid")]
    Usage,
    #[error("the Jev log metadata is invalid: {0}")]
    Metadata(#[from] CallbackMetadataError),
    #[error("the Jev log parameters are invalid: {0}")]
    Verdict(#[from] ClassifierVerdictError),
    #[error("the Jev response log was not dispatched: {message}")]
    Dispatch { message: String },
}

impl JevLogRecord {
    // every condition _log_response checks: an object body with a valid usage, and forwardable metadata
    pub(super) fn new(
        request: &JevSystemOneRequest,
        reply: &JevHttpReply,
        request_kwargs: Option<&RequestKwargs>,
        started_at: SystemTime,
        finished_at: SystemTime,
    ) -> Result<Self, JevLogError> {
        let body: Json = serde_json::from_slice(&reply.body).map_err(|_error| JevLogError::Body)?;
        let Json::Object(fields) = &body else {
            return Err(JevLogError::Body);
        };
        if !usage_is_valid(fields.get("usage")) {
            return Err(JevLogError::Usage);
        }
        let session = parent_session_kwargs(request_kwargs);
        let model = request.model.as_str();
        Ok(Self {
            model: format!("typesafe/{model}"),
            message_content: request.state.clone(),
            call_type: "pass_through_endpoint",
            function_id: "jev_classifier",
            trace_id: text_field(&session, "litellm_trace_id"),
            session_id: text_field(&session, "litellm_session_id"),
            turn_off_message_logging: effective_logging_off(request_kwargs)?,
            metadata: merged_metadata(request_kwargs)?,
            user: user(request_kwargs),
            request_body_model: request.model.clone(),
            url_route: reply.url.clone(),
            custom_llm_provider: "typesafe",
            response_model: response_model(fields),
            response_body: fields.clone(),
            status: reply.status,
            started_at,
            finished_at,
        })
    }
}

// JevUsage | None: absent and null are both valid, anything else must satisfy the strict integer fields
fn usage_is_valid(value: Option<&Json>) -> bool {
    let Some(found) = value else {
        return true;
    };
    if matches!(found, Json::Null) {
        return true;
    }
    serde_json::to_string(found).is_ok_and(|text| serde_json::from_str::<JevUsage>(&text).is_ok())
}

// metadata and litellm_metadata merge in that order, then forwarded_internal_call_metadata stamps the origin
fn merged_metadata(
    request_kwargs: Option<&RequestKwargs>,
) -> Result<RequestKwargs, CallbackMetadataError> {
    let mut parent = RequestKwargs::new();
    if let Some(kwargs) = request_kwargs {
        for key in ["metadata", "litellm_metadata"] {
            if let Some(Json::Object(metadata)) = kwargs.get(key) {
                parent.extend(
                    metadata
                        .iter()
                        .map(|(name, value)| (name.clone(), value.clone())),
                );
            }
        }
    }
    let mut metadata = forward(&parent, Origin::AutorouterClassifier, Forwarding::Attached)?;
    metadata.insert(
        INTERNAL_CALL_ORIGIN_KEY.to_owned(),
        Json::Text(CLASSIFIER_CALL_ORIGIN.to_owned()),
    );
    Ok(metadata)
}

fn user(request_kwargs: Option<&RequestKwargs>) -> Option<String> {
    match request_kwargs?.get("user") {
        Some(Json::Text(user)) => Some(user.clone()),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    }
}

fn text_field(kwargs: &RequestKwargs, key: &str) -> Option<String> {
    match kwargs.get(key) {
        Some(Json::Text(text)) => Some(text.clone()),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    }
}

fn response_model(fields: &IndexMap<String, Json>) -> Option<String> {
    match fields.get("model") {
        Some(Json::Text(model)) => Some(model.clone()),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    }
}
