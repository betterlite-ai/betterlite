use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;

use super::GoogleGeneration;
use super::pipeline::{Held, VERSION};
use crate::api::genai_routes::ports::{GenerateContentCall, GenerationAnswer, GenerationBody};
use crate::api::llm_api_exception::LlmApiFailure;
use crate::api::response_tail::google::GoogleStream;
use crate::app::inference::json_tail::{TailCall, finish_json};
use crate::messages_call::outcome::MessagesOutcome;

pub(super) async fn answer(
    generation: &GoogleGeneration,
    call: &GenerateContentCall<'_, UserAPIKeyAuth>,
    held: &mut Held,
    outcome: MessagesOutcome,
) -> Result<GenerationAnswer, LlmApiFailure> {
    let state = &generation.state;
    let tail = TailCall {
        state,
        key: call.key,
        request: call.request,
        call_id: held.call_id.as_deref(),
        version: VERSION,
    };
    let (headers, body) = match outcome {
        MessagesOutcome::Stream { source, hidden } => {
            let logging = held
                .logging
                .as_ref()
                .and_then(|lent| lent.lock().unwrap_or_else(PoisonError::into_inner).take())
                .map(|written| Arc::new(Mutex::new(written)));
            let preparation = GoogleStream {
                state,
                logging,
                client_model: None,
            };
            let (headers, stream) = preparation
                .prepare(&tail, &held.data, source, hidden)
                .await?;
            (headers, GenerationBody::Events(stream))
        }
        MessagesOutcome::Message { body, hidden } => {
            let answered = finish_json(&tail, &mut held.data, body, hidden).await?;
            (answered.headers, GenerationBody::Json(answered.body))
        }
    };
    Ok(GenerationAnswer { headers, body })
}
