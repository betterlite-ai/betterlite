use std::sync::{Arc, OnceLock};

use betterlite_core::operation::text_completion::ChatCallAnswer;
use betterlite_models::decisions::Json;
use betterlite_openai::files::stream::flatten_headers;
use opentelemetry::Context;

use crate::api::responses_routes::handler::retain_log_headers;

// A direct completion has no HTTP TextStep to keep the chat reply's original headers.
#[derive(Clone, Default)]
pub(super) struct ChatHeaders(pub(super) Arc<OnceLock<Json>>);

pub(crate) fn capture_chat(answer: &ChatCallAnswer) {
    let context = Context::current();
    if let Some(slot) = context.get::<ChatHeaders>()
        && let ChatCallAnswer::Buffered(result) = answer
    {
        slot.0.get_or_init(|| {
            let mut raw = flatten_headers(&result.upstream_headers);
            retain_log_headers(&mut raw);
            let entries = raw
                .into_iter()
                .map(|(name, value)| (name, Json::Text(value)));
            Json::Object(entries.collect())
        });
    }
}
