use betterlite_interactions::types::json::Object;
use betterlite_interactions::types::response::{InteractionsApiResponse, InteractionsStreamChunk};
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_streams::assembler::ChatStreamAssembler;
use betterlite_logging::logging_success::ports::StreamAssembler;
use betterlite_logging::logging_success::recognized::is_interactions_create;
use betterlite_logging::logging_success::types::{SuccessError, SuccessMode, SuccessResult};
use betterlite_models::decisions::Json;
use serde::Serialize;
use serde::de::DeserializeOwned;

mod anthropic;
mod chat;
pub mod gemini;
pub mod responses;
mod served;
mod tests;

pub struct LoggedStreamAssembler {
    pub chat: ChatStreamAssembler,
    pub gemini: gemini::Transform,
}

impl StreamAssembler for LoggedStreamAssembler {
    fn assemble(
        &self,
        state: &LoggingState,
        result: &SuccessResult,
        mode: SuccessMode,
    ) -> Option<Json> {
        if state.stream != Some(true) {
            return None;
        }
        if let Some(complete) = self.chat.assemble(state, result, mode) {
            return Some(complete);
        }
        if let SuccessResult::Other(Json::Object(event)) = result
            && let Some(response) = responses::assemble_responses_event(event)
        {
            return Some(response);
        }
        if is_interactions_create(&state.call_type)
            && let Json::Object(fields) = result.response()
            && let Ok(chunk) = convert(fields)
        {
            let response = assemble_completed_interaction(&chunk)?;
            return convert(&response).ok();
        }
        None
    }

    fn logged_result(
        &self,
        state: &mut LoggingState,
        mut result: SuccessResult,
    ) -> Result<SuccessResult, SuccessError> {
        match state.call_type.as_str() {
            "anthropic_messages" => {
                let mut logged = anthropic::message(state, result)?;
                if let Some(id) = &state.streamed_anthropic_message_id
                    && let Json::Object(fields) = &mut logged
                {
                    fields.insert("id".to_owned(), Json::Text(id.clone()));
                }
                Ok(SuccessResult::Chat(logged))
            }
            "generate_content" | "agenerate_content" => {
                gemini::generate(state, self.gemini).map(SuccessResult::Chat)
            }
            "send_message" | "asend_message" => {
                let (SuccessResult::Other(response)
                | SuccessResult::Chat(response)
                | SuccessResult::Chunk(response)
                | SuccessResult::Typed(response)
                | SuccessResult::Embeddings(response)) = &mut result;
                if let Json::Object(fields) = response
                    && let Some(usage) = state
                        .model_call_details
                        .get("usage")
                        .filter(|value| !matches!(value, Json::Null))
                {
                    fields.insert("usage".to_owned(), usage.clone());
                }
                Ok(result)
            }
            _ => Ok(result),
        }
    }
}

#[must_use]
pub fn assemble_completed_interaction(
    chunk: &InteractionsStreamChunk,
) -> Option<InteractionsApiResponse> {
    if chunk.event_type.as_deref() == Some("interaction.completed")
        && let Some(interaction) = &chunk.interaction
    {
        return convert(interaction).ok();
    }
    if chunk.status.as_deref() != Some("completed") {
        return None;
    }
    Some(InteractionsApiResponse {
        id: chunk.id.clone(),
        object: chunk.object.clone(),
        model: chunk.model.clone(),
        agent: chunk.agent.clone(),
        status: chunk.status.clone(),
        created: chunk.created.clone(),
        updated: chunk.updated.clone(),
        outputs: chunk.outputs.clone(),
        steps: chunk.steps.clone(),
        usage: chunk.usage.clone(),
        extra: chunk.extra.clone(),
        hidden_params: Object::new(),
    })
}

fn convert<Source, Target>(value: &Source) -> Result<Target, SuccessError>
where
    Source: Serialize,
    Target: DeserializeOwned,
{
    serde_json::to_value(value)
        .and_then(serde_json::from_value)
        .map_err(|source| SuccessError::PayloadJson { source })
}
