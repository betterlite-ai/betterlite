use betterlite_azure::passthrough::logging::ChatStreamAssembly;
use betterlite_openai::compatible_wire::system_clock;
use betterlite_openai::openai_base_config::Object;
use betterlite_streaming::collected_assembly::counter::{CollectedCounter, count_messages};
use betterlite_streaming::collected_assembly::silent::{NoCosts, silent_hooks};
use betterlite_streaming::streamed_response_assembly::response::{ChatResponse, Response};
use betterlite_tokenizer::count::error::CountError;
use betterlite_tokenizer::count::request::Message;
use futures_util::FutureExt as _;
use uuid::Uuid;

use super::{RelayAssemblyRequest, RelayTokenCounter, complete_streaming_response};

// The relay logging path is sync, and the bundled counter's futures are ready at once.
impl RelayTokenCounter for CollectedCounter {
    fn count_messages(&self, model: &str, messages: &[Message]) -> Result<i64, CountError> {
        count_messages(self, model, Some(messages))
    }

    fn count_text(&self, text: &str) -> Result<i64, CountError> {
        i64::try_from(self.engine.encode(text)?.len()).map_err(|_conversion| CountError::Overflow)
    }

    fn count_response_text(&self, _model: &str, text: &str) -> Result<i64, CountError> {
        self.count_text(text)
    }
}

// Azure's chat stream goes through the OpenAI pass-through builder over the relayed chunks it collected.
#[derive(Debug)]
pub(crate) struct CollectedChatAssembly {
    pub(crate) counter: CollectedCounter,
}

impl ChatStreamAssembly for CollectedChatAssembly {
    fn complete_streaming_response(
        &self,
        chunks: &[String],
        model: &str,
        messages: Option<&[Object]>,
    ) -> Option<Object> {
        let typed = typed_messages(messages);
        let costs = NoCosts;
        let request = RelayAssemblyRequest {
            chunks,
            model,
            messages: typed.as_deref(),
            counter: &self.counter,
            costs: &costs,
            identify: Uuid::new_v4,
            clock: system_clock,
        };
        let hooks = silent_hooks().ok()?;
        let assembled = complete_streaming_response(&request, &hooks)
            .now_or_never()
            .flatten()?;
        let Response::Chat(chat) = assembled else {
            return None;
        };
        logged_stream_body(chat.as_ref())
    }
}

// LiteLLM dumps the streamed ModelResponse without its private _hidden_params and fills the payload's hidden_params from them.
pub(crate) fn logged_stream_body(chat: &ChatResponse) -> Option<Object> {
    let encoded = serde_json::to_value(chat).ok()?;
    let mut body: Object = serde_json::from_value(encoded).ok()?;
    let hidden = body.shift_remove("hidden_params")?;
    body.insert("_hidden_params".to_owned(), hidden);
    Some(body)
}

// A relayed message the tokenizer's own model cannot read is left out, as LiteLLM's counter skips keys it cannot count.
fn typed_messages(messages: Option<&[Object]>) -> Option<Vec<Message>> {
    let list = messages?;
    let mut typed = Vec::with_capacity(list.len());
    for message in list {
        let decoded: Result<Message, serde_json::Error> =
            serde_json::to_value(message).and_then(serde_json::from_value);
        if let Ok(parsed) = decoded {
            typed.push(parsed);
        }
    }
    Some(typed)
}
