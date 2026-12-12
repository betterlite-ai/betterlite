use std::collections::BTreeMap;

use betterlite_openai::chat::ChatMessage;
use betterlite_openai::chat_content::{ChatContent, Mode, RefuseDownloads};
use betterlite_prompts::arguments::json::{Json, Object};

use super::super::support::rejected;
use crate::operation::OperationError;
use crate::prepared::body::convert;

// B1428's openai_like handler runs the OpenAI GPT message transform and forwards optional_params as given.
pub(super) fn body(
    model: &str,
    messages: &[ChatMessage],
    optional: &Object,
    api_base: &str,
) -> Result<Object, OperationError> {
    let environment = BTreeMap::<String, String>::new();
    let transformed = ChatContent {
        model,
        messages,
        optional_params: optional,
        // the GPT sentinel with a non-OpenAI base keeps cache_control, as the handler's message-only transform does
        provider: Some("openai"),
        api_base: Some(api_base),
        global_api_base: None,
        openai_system_messages_first: false,
        environment: &environment,
        downloads: &RefuseDownloads,
    }
    .transform(Mode::Sync)
    .map_err(rejected)?;
    let mut body = Object::from([
        (String::from("model"), Json::Text(model.to_owned())),
        (String::from("messages"), convert(transformed.messages)?),
    ]);
    for (name, value) in optional {
        body.insert(name.clone(), value.clone());
    }
    Ok(body)
}
