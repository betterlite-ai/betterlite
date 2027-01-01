use std::sync::{Arc, OnceLock};

use betterlite_core::operation::text_completion::ChatCallAnswer;
use betterlite_models::decisions::Json;
use betterlite_openai::completion_chat_bridge::CompletionEndpoint;
use betterlite_openai::files::stream::flatten_headers;
use betterlite_sdk::router_call_contract::error::GenericError;
use opentelemetry::{Context, context::FutureExt as _};

use super::diagnostics;
use crate::api::responses_routes::handler::retain_log_headers;
use crate::app::inference::router_calls::text_executors::{Answer, ProviderCall};

// A direct completion has no HTTP TextStep to keep the chat reply's original headers.
#[derive(Clone, Default)]
struct ChatHeaders(Arc<OnceLock<Json>>);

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

pub(super) async fn complete(
    provider: ProviderCall<'_>,
    endpoint: CompletionEndpoint,
) -> Result<Answer, GenericError> {
    let slot = ChatHeaders::default();
    let context = diagnostics::context(&provider, Some(endpoint)).with_value(slot.clone());
    let call = Box::pin(provider.complete()).with_context(context);
    let (output, mut hidden) = call.await?;
    if let Some(headers) = slot.0.get() {
        hidden.insert("headers".to_owned(), headers.clone());
    }
    Ok((output, hidden))
}
