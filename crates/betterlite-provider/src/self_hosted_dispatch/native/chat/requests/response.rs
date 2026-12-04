use std::collections::BTreeMap;

use betterlite_http::proxy::UpstreamResponse;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_openai::compatible_wire::system_clock;
use betterlite_prompts::arguments::json::Json;
use http::HeaderMap;
use indexmap::IndexMap;

use crate::ollama_chat::ids::RandomIds;
use crate::ollama_chat::reply::{
    ReplyInput as OllamaChatReplyInput, transform_response as ollama_chat_reply,
};
use crate::ollama_generate::reply::{
    ReplyInput as GenerateReplyInput, transform_response as ollama_generate_reply,
};
use crate::operation::OperationError;
use crate::petals::error::PetalsError;
use crate::petals::reply::{ReplyInput as PetalsReplyInput, transform_response as petals_reply};
use crate::petals::request::RequestBody as PetalsRequestBody;
use crate::self_hosted_dispatch::native::counter::RuntimeCount;
use crate::self_hosted_dispatch::native::{ChatCall, header_map, raised};

use super::super::replies;

pub(super) async fn generate_reply(
    call: &ChatCall,
    counter: &RuntimeCount<'_>,
    request_data: &IndexMap<String, Json>,
    body: &[u8],
) -> Result<ChatResponse, OperationError> {
    let ids = RandomIds;
    let reply = ollama_generate_reply(
        &GenerateReplyInput {
            model: &call.model,
            body,
            request_data,
            created: system_clock(),
        },
        counter,
        &ids,
    )
    .await
    .map_err(|error| raised(error.status(), error.to_string()))?;
    Ok(replies::chat_response(
        replies::ChatReply::Ollama(reply),
        call.client_model.as_deref(),
    ))
}

pub(super) async fn chat_reply(
    call: &ChatCall,
    counter: &RuntimeCount<'_>,
    request_data: &IndexMap<String, Json>,
    litellm_params: &IndexMap<String, Json>,
    body: &[u8],
) -> Result<ChatResponse, OperationError> {
    let ids = RandomIds;
    let reply = ollama_chat_reply(
        &OllamaChatReplyInput {
            model: &call.model,
            body,
            request_data,
            litellm_params,
            messages: &call.messages,
            created: system_clock(),
        },
        counter,
        &ids,
    )
    .await
    .map_err(|error| raised(error.status(), error.to_string()))?;
    Ok(replies::chat_response(
        replies::ChatReply::Ollama(reply),
        call.client_model.as_deref(),
    ))
}

pub(super) async fn petal_reply(
    call: &ChatCall,
    counter: &RuntimeCount<'_>,
    request: &PetalsRequestBody,
    checked: &UpstreamResponse,
) -> Result<ChatResponse, OperationError> {
    let headers = response_headers(&checked.headers);
    let reply = petals_reply(
        &PetalsReplyInput {
            body: &checked.body,
            status: checked.status,
            headers: &headers,
            prompt: request.inputs.as_deref(),
            model: &call.model,
            created: system_clock(),
        },
        counter,
    )
    .await
    .map_err(petals_failure)?;
    Ok(replies::chat_response(
        replies::ChatReply::Petals(reply),
        call.client_model.as_deref(),
    ))
}

fn petals_failure(error: PetalsError) -> OperationError {
    let headers = header_map(Some(&error.headers)).unwrap_or_default();
    OperationError::Provider {
        response: Box::new(UpstreamResponse {
            status: error.status_code,
            headers,
            body: error.message.into_bytes(),
        }),
    }
}

fn response_headers(headers: &HeaderMap) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for (name, value) in headers {
        if let Ok(text) = value.to_str() {
            map.insert(name.as_str().to_owned(), text.to_owned());
        }
    }
    map
}

mod tests;
