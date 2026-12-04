use async_trait::async_trait;
use betterlite_prompts::message_content::Message;
use betterlite_tokenizer::count::Counter;
use betterlite_tokenizer::count::error::CountError;
use betterlite_tokenizer::count::request::{Message as CountMessage, TextInput, TokenRequest};
use tokio::runtime::Handle;

use crate::ollama_chat::usage::TokenCounter as ChatCounter;
use crate::ollama_generate::embed::TokenEncoder;
use crate::petals::reply::TokenCounter as PetalsCounter;
use crate::triton::embedding::TextTokenCounter;

// LiteLLM's token_counter over the runtime's Counter, for every native member that hands a reply or a request a text.
pub(super) struct RuntimeCount<'runtime> {
    counter: &'runtime Counter,
    model: &'runtime str,
}

impl<'runtime> RuntimeCount<'runtime> {
    pub(super) const fn new(counter: &'runtime Counter, model: &'runtime str) -> Self {
        Self { counter, model }
    }

    async fn counted(&self, text: &str) -> Option<usize> {
        let input = TextInput::One(text.to_owned());
        self.count_request(Some(&input), None).await
    }

    async fn count_request(
        &self,
        text: Option<&TextInput>,
        messages: Option<&[CountMessage]>,
    ) -> Option<usize> {
        let request = TokenRequest {
            model: self.model,
            custom_tokenizer: None,
            text,
            messages,
            count_response_tokens: None,
            tools: None,
            tool_choice: None,
        };
        self.counter.count(&request).await.ok()
    }
}

#[async_trait]
impl ChatCounter for RuntimeCount<'_> {
    async fn count_messages(&self, messages: &[Message]) -> Option<u64> {
        let converted: Result<Vec<CountMessage>, _> = messages
            .iter()
            .map(|message| {
                serde_json::to_value(message).and_then(serde_json::from_value::<CountMessage>)
            })
            .collect();
        let counted = converted.ok()?;
        let total = self.count_request(None, Some(&counted)).await?;
        u64::try_from(total).ok()
    }

    async fn count_text(&self, text: &str) -> Option<u64> {
        let count = self.counted(text).await?;
        u64::try_from(count).ok()
    }
}

#[async_trait]
impl TokenEncoder for RuntimeCount<'_> {
    // the Ollama embedding reply only reads the length, so the ids stay zeroes
    async fn encode(&self, text: &str) -> Result<Vec<u32>, CountError> {
        let input = TextInput::One(text.to_owned());
        let request = TokenRequest {
            model: self.model,
            custom_tokenizer: None,
            text: Some(&input),
            messages: None,
            count_response_tokens: None,
            tools: None,
            tool_choice: None,
        };
        let count = self.counter.count(&request).await?;
        Ok(vec![0_u32; count])
    }
}

#[async_trait]
impl PetalsCounter for RuntimeCount<'_> {
    async fn count_text(&self, text: &str) -> Option<i64> {
        let count = self.counted(text).await?;
        i64::try_from(count).ok()
    }
}

impl TextTokenCounter for RuntimeCount<'_> {
    // the Triton embedding transform is synchronous, so the count bridges into the async runtime
    fn count_text(&self, model: &str, text: &str) -> Option<usize> {
        let input = TextInput::One(text.to_owned());
        let request = TokenRequest {
            model,
            custom_tokenizer: None,
            text: Some(&input),
            messages: None,
            count_response_tokens: None,
            tools: None,
            tool_choice: None,
        };
        tokio::task::block_in_place(|| {
            Handle::current()
                .block_on(self.counter.count(&request))
                .ok()
        })
    }
}
