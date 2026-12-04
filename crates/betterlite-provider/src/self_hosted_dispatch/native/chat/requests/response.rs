use std::collections::BTreeMap;

use betterlite_http::proxy::UpstreamResponse;
use betterlite_openai::compatible_wire::system_clock;
use http::HeaderMap;

use super::Reply;
use crate::ollama_chat::ids::RandomIds;
use crate::ollama_chat::reply::{
    OllamaChatResponse, ReplyInput as OllamaChatReplyInput, transform_response as ollama_chat_reply,
};
use crate::ollama_generate::error::OllamaGenerateError;
use crate::ollama_generate::reply::{
    ReplyInput as GenerateReplyInput, transform_response as ollama_generate_reply,
};
use crate::operation::OperationError;
use crate::petals::error::PetalsError;
use crate::self_hosted_dispatch::native::counter::RuntimeCount;
use crate::self_hosted_dispatch::native::{ChatCall, failure, header_map, raised};

pub(super) async fn ollama_reply(
    call: &ChatCall,
    counter: &RuntimeCount<'_>,
    stage: &Reply,
    body: &[u8],
) -> Result<OllamaChatResponse, OperationError> {
    let ids = RandomIds;
    let created = system_clock();
    let result = match stage {
        Reply::Generate(request_data) => {
            ollama_generate_reply(
                &GenerateReplyInput {
                    model: &call.model,
                    body,
                    request_data,
                    created,
                },
                counter,
                &ids,
            )
            .await
        }
        Reply::Chat(request_data, litellm_params) => ollama_chat_reply(
            &OllamaChatReplyInput {
                model: &call.model,
                body,
                request_data,
                litellm_params,
                messages: &call.messages,
                created,
            },
            counter,
            &ids,
        )
        .await
        .map_err(OllamaGenerateError::from),
        Reply::Triton { .. } | Reply::Petals(_) => {
            return Err(failure(String::from("expected an Ollama reply")));
        }
    };
    result.map_err(|error| raised(error.status(), error.to_string()))
}

pub(super) fn petals_failure(error: PetalsError) -> OperationError {
    let headers = header_map(Some(&error.headers)).unwrap_or_default();
    OperationError::Provider {
        response: Box::new(UpstreamResponse {
            status: error.status_code,
            headers,
            body: error.message.into_bytes(),
        }),
    }
}

pub(super) fn response_headers(headers: &HeaderMap) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for (name, value) in headers {
        if let Ok(text) = value.to_str() {
            map.insert(name.as_str().to_owned(), text.to_owned());
        }
    }
    map
}

mod tests;
