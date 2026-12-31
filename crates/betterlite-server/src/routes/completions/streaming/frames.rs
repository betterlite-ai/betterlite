use std::collections::VecDeque;
use std::io;
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Bytes;
use betterlite_core::operation::text_stream::TextStreamFailure;
use betterlite_error::dispatch::{
    RawExceptionBody, RawExceptionBodyDetail, RawExceptionInnerError,
};
use betterlite_error::envelope::ErrorResponse;
use betterlite_error::error::ErrorClass;
use betterlite_http::error::ProviderFailure;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::text_completion_stream::{DONE_FRAME, without_nulls};
use betterlite_redact::secret::Redactor;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;

use crate::app::inference::chat_stream::end_of_stream::finish_stream;
use crate::proxy_logging::failure_ports::json::text as reported_text;
use crate::routes::completions::success_log::StreamExits;
use crate::server::error::{
    classify_stream_failure, failure_envelope as provider_envelope, reported_status, write_error,
};
use crate::spend::failure::metadata::as_object;

use super::{chunks::Origin, pump::FrameSource};

// the text wrapper's chunks as the route's SSE frames
pub(super) struct ChunkFrames {
    pub(super) body: BoxStream<'static, Result<Json, TextStreamFailure>>,
    // a stepped call's end of stream, logged once the body drains without an error
    pub(super) end: Option<Arc<StreamExits>>,
}

#[async_trait]
impl FrameSource<io::Error> for ChunkFrames {
    type Item = Bytes;

    // A drained body still yields the [DONE] end marker the route's pump expects.
    async fn fill(&mut self, pending: &mut VecDeque<Bytes>) -> Result<bool, io::Error> {
        let Some(item) = self.body.next().await else {
            if let Some(exits) = &self.end {
                finish_stream(&exits.end).await;
            }
            pending.push_back(Bytes::from_static(DONE_FRAME.as_bytes()));
            return Ok(true);
        };
        let chunk = item.map_err(io::Error::other)?;
        let value = serde_json::to_value(&chunk).map_err(io::Error::other)?;
        let failed = matches!(&chunk, Json::Object(fields) if fields.contains_key("error"));
        let payload = if failed { value } else { without_nulls(value) };
        let text = serde_json::to_string(&payload).map_err(io::Error::other)?;
        pending.push_back(Bytes::from(format!("data: {text}\n\n")));
        // a provider error event ends LiteLLM's stream on its own, without a [DONE]
        Ok(failed)
    }
}

pub(crate) fn failure_envelope(
    failure: &ProviderFailure,
    model: &str,
    origin: &Origin,
    redactor: Option<&Redactor>,
) -> serde_json::Result<String> {
    let slug = match origin {
        Origin::Provider(provider) => provider.slug.as_str(),
        Origin::Bedrock => "bedrock",
    };
    provider_envelope(failure, model, slug, redactor)
}

pub(super) fn stream_error_envelope(
    provider: &str,
    model: &str,
    reported: &Json,
    redactor: &Redactor,
    started: bool,
) -> ErrorResponse {
    let outer = reported_message(reported);
    // A first-frame error keeps its message-only classification and plain status code.
    let object = as_object(reported).filter(|_| started);
    let detail = object
        .and_then(|fields| fields.get("error"))
        .and_then(as_object);
    let nested = detail
        .and_then(|fields| reported_text(fields.get("message")))
        .filter(|text| !text.is_empty());
    // get_error_message falls back to the nested message when the outer one is empty
    let message = match &nested {
        Some(text) if outer.is_empty() => text.clone(),
        Some(_) | None => outer,
    };
    let read = object.map(|fields| event_failure(fields, detail, &message));
    let class = classify_stream_failure(provider, model, &message, read, redactor);
    // Azure's content policy error prefers the nested message outright
    let azure_policy = matches!(provider, "azure" | "azure_text")
        && matches!(class, ErrorClass::ContentPolicyViolation(_));
    let routing = nested.filter(|_| azure_policy).unwrap_or(message);
    let metadata = class.metadata();
    write_error(
        metadata.status_code,
        (metadata.error_type, metadata.param),
        started.then_some(routing.as_str()),
        redactor,
    )
}

fn event_failure(
    fields: &JsonObject,
    detail: Option<&JsonObject>,
    message: &str,
) -> (Option<u16>, RawExceptionBody) {
    let status = ["status_code", "code"]
        .into_iter()
        .find_map(|key| fields.get(key).and_then(reported_status));
    let body = RawExceptionBody {
        kind: reported_text(fields.get("type")),
        param: reported_text(fields.get("param")),
        code: reported_text(fields.get("code")),
        message: Some(message.to_owned()),
        error: detail.map(error_detail),
    };
    (status, body)
}

fn error_detail(fields: &JsonObject) -> RawExceptionBodyDetail {
    // Azure can send a numeric code alongside a valid type and policy marker.
    let text = |key| reported_text(fields.get(key));
    let inner = |key| {
        fields
            .get(key)
            .and_then(as_object)
            .map(|object| RawExceptionInnerError {
                code: reported_text(object.get("code")),
            })
    };
    RawExceptionBodyDetail {
        kind: text("type"),
        param: text("param"),
        code: text("code"),
        message: text("message"),
        inner_error: inner("inner_error"),
        innererror: inner("innererror"),
    }
}

fn reported_message(reported: &Json) -> String {
    match reported {
        Json::Object(fields) => reported_text(fields.get("message")).unwrap_or_default(),
        Json::Text(text) => text.clone(),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) => {
            serde_json::to_string(reported).unwrap_or_default()
        }
    }
}
