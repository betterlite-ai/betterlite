use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_a2a::a2a_text::extract_text_from_a2a_response;
use betterlite_a2a::pydantic_ai_submit::{AgentCall, DEFAULT_TIMEOUT, send_and_poll_raw};
use betterlite_core::api::genai_chat_output::{Candidate, Content, GenerateContentResponse, Part};
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_prompts::message_content::Message;
use betterlite_provider::a2a_chat::MAX_TEXT_DEPTH;
use betterlite_provider::a2a_chat::request::transform_request;
use betterlite_provider::ollama_chat::ids::RandomIds;
use betterlite_sdk::call_wrapper::error::plain_error;
use serde::Deserialize;

use super::direct::sdk_failure;
use crate::app::agents::a2a_ports::transports::A2aHttp;
use crate::app::inference::google_sdk_call::{GoogleSdkCall, converted};
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};

// Only route_a2a_model supplies this bridge with an authorized registry URL.
pub(super) struct AgentCompletion(pub(super) Arc<GoogleSdkCall>);

#[derive(Deserialize)]
struct AgentInput {
    model: String,
    contents: Json,
    api_base: String,
}

#[async_trait]
impl MessagesDispatch for AgentCompletion {
    async fn dispatch(
        &self,
        data: JsonMap,
        _logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let failed = |class| sdk_failure(&class);
        let input: AgentInput = converted(data).map_err(failed)?;
        let messages = self
            .0
            .session
            .translate_contents(&input.model, &input.contents)
            .map_err(|error| failed(plain_error(&error.to_string())))?;
        let chat: Vec<Message> = converted(messages).map_err(failed)?;
        let request = transform_request(&chat, &Object::new(), &RandomIds)
            .map_err(|error| failed(plain_error(&error.to_string())))?;
        let call = AgentCall {
            api_base: &input.api_base,
            request_id: &request.id,
            params: &request.params,
            timeout: DEFAULT_TIMEOUT,
            headers: &BTreeMap::new(),
        };
        let http = A2aHttp {
            client: self.0.executor.client.clone(),
        };
        let reply = send_and_poll_raw(&http, &call)
            .await
            .map_err(|error| failed(plain_error(&error.to_string())))?;
        let text =
            extract_text_from_a2a_response(&converted(reply).map_err(failed)?, MAX_TEXT_DEPTH)
                .map_err(|error| failed(plain_error(&error.to_string())))?;
        let response = generation(text);
        Ok(MessagesOutcome::Message {
            body: converted(response).map_err(failed)?,
            hidden: JsonMap::new(),
        })
    }
}

fn generation(text: String) -> GenerateContentResponse {
    let candidate = Candidate {
        content: Content {
            role: "model",
            parts: vec![Part::Text { text }],
        },
        finish_reason: Some("STOP"),
        index: 0,
        safety_ratings: Vec::new(),
    };
    GenerateContentResponse {
        candidates: vec![candidate],
        usage_metadata: None,
    }
}
