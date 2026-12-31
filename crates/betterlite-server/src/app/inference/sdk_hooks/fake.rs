use std::sync::{Arc, OnceLock};

use async_stream::stream;
use betterlite_core::api::chat_agentic_loop::{
    ChatLoopResult, LoggingHandle, fake_stream::FakeStreamPort,
};
use betterlite_core::api::response_chat_dispatch::{
    input::StreamStamps, port::TypedChunkStream as _, stream::MockStream,
};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_wrapper::error::{CallError, plain_error};
use futures_util::StreamExt as _;
use serde_json::value::RawValue;

// The loop port carries infallible chunks. Surface conversion failures when the target collects them.
#[derive(Default)]
pub(super) struct GatewayFakeStream {
    pub(super) error: Arc<OnceLock<CallError>>,
}

impl FakeStreamPort for GatewayFakeStream {
    fn wrap_model_response(
        &self,
        response: Box<RawValue>,
        model: &str,
        provider: &str,
        _logging: &LoggingHandle<'_>,
    ) -> ChatLoopResult {
        let replay = serde_json::from_str(response.get())
            .map(|chat| MockStream::new(chat, provider, model, StreamStamps::default()));
        let failure = Arc::clone(&self.error);
        let chunks = stream! {
            let mut source = match replay {
                Ok(source) => source,
                Err(error) => {
                    failure.get_or_init(|| CallError::from(plain_error(&error.to_string())));
                    return;
                }
            };
            loop {
                match source.next_chunk().await {
                    Ok(None) => break,
                    Ok(Some(mut chunk)) => {
                        public_fields(&mut chunk);
                        match transcode(&chunk) {
                            Ok(value) => yield value,
                            Err(error) => {
                                failure.get_or_init(|| CallError::from(plain_error(&error.to_string())));
                                break;
                            }
                        }
                    }
                    Err(error) => {
                        failure.get_or_init(|| CallError::from(plain_error(&error.to_string())));
                        break;
                    }
                }
            }
        };
        ChatLoopResult::Stream(chunks.boxed())
    }
}

fn public_fields(chunk: &mut Json) {
    let Json::Object(fields) = chunk else { return };
    fields.shift_remove("_hidden_params");
    fields.shift_remove("provider_specific_fields");
    if let Some(Json::List(choices)) = fields.get_mut("choices") {
        for choice in choices {
            if let Json::Object(item) = choice
                && let Some(Json::Object(delta)) = item.get_mut("delta")
            {
                for key in ["audio", "images", "annotations", "provider_specific_fields"] {
                    delta.shift_remove(key);
                }
            }
        }
    }
}
