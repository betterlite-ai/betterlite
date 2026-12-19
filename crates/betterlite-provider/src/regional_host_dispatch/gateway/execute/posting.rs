use std::str::from_utf8;

use betterlite_models::decisions::Json as LogJson;
use betterlite_prompts::message_content::Message;

use crate::operation::OperationError;
use crate::prepared::Upstream;
use crate::prepared::deployment::Deployment;

use super::{header_map, post_call};

// nlp_cloud posts a buffered reply's text; _complete_custom_openai posts a provider error's text with its headers and a null after a stream.
pub(super) enum Posted {
    Body,
    Failure,
}

pub(super) fn logged(
    deployment: &Deployment,
    sent: &Upstream,
    model: &str,
    messages: &[Message],
    posted: Posted,
) -> Result<(), OperationError> {
    let Some(runtime) = deployment.regional.as_deref() else {
        return Ok(());
    };
    match (sent, posted) {
        (Upstream::Buffered(response), Posted::Body) => {
            let text = from_utf8(&response.body).unwrap_or_default();
            post_call(
                runtime,
                model,
                messages,
                LogJson::Text(text.to_owned()),
                None,
            )
        }
        (Upstream::Buffered(response), Posted::Failure) if response.status >= 400 => {
            let headers = header_map(&response.headers);
            let text = from_utf8(&response.body).unwrap_or_default();
            post_call(
                runtime,
                model,
                messages,
                LogJson::Text(text.to_owned()),
                Some(&headers),
            )
        }
        (Upstream::Streaming(_), Posted::Failure) => {
            post_call(runtime, model, messages, LogJson::Null, None)
        }
        (Upstream::Buffered(_), Posted::Failure)
        | (Upstream::Streaming(_), Posted::Body)
        | (Upstream::Anthropic(_), Posted::Body | Posted::Failure) => Ok(()),
    }
}
