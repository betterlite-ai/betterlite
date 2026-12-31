pub mod default_encoding;
pub mod error;
pub mod messages;
pub mod request;
pub mod runtime;
pub mod settings;
mod tests;
pub mod text;
pub mod wire;

use std::sync::Arc;

use betterlite_models::catalog::ModelCatalog;
use betterlite_models::source::CatalogStore;

use crate::engine::limits::CountingService;
use crate::engine::selection::Selector;
use crate::selection::openai_tokenizer_encoding_name;

use error::CountError;
use request::{SelectedTokenizer, TextInput, TokenRequest};
use settings::Settings;
use text::{Counted, Texter};

pub struct Counter {
    selector: Arc<Selector>,
    service: Arc<CountingService>,
    model_cost: Arc<CatalogStore>,
    settings: Settings,
}

impl Counter {
    #[must_use]
    pub const fn new(
        selector: Arc<Selector>,
        service: Arc<CountingService>,
        model_cost: Arc<CatalogStore>,
        settings: Settings,
    ) -> Self {
        Self {
            selector,
            service,
            model_cost,
            settings,
        }
    }

    pub async fn count(&self, request: &TokenRequest<'_>) -> Result<usize, CountError> {
        if self.settings.disabled {
            return Ok(0);
        }
        if request.text.is_some() && request.messages.is_some() {
            return Err(CountError::TextAndMessages);
        }
        // one snapshot for the whole count, so the message accounting and the encoding read the same map
        let snapshot = self.model_cost.load();
        let catalog = snapshot.catalog.as_ref();
        match request.text {
            Some(text) => self.count_text(request, text, catalog).await,
            None => match request.messages {
                Some(messages) => self.count_message_tokens(request, messages, catalog).await,
                None => Err(CountError::MissingInput),
            },
        }
    }

    async fn count_text(
        &self,
        request: &TokenRequest<'_>,
        text: &TextInput,
        catalog: &ModelCatalog,
    ) -> Result<usize, CountError> {
        if request.tools.is_some_and(|tools| !tools.is_empty()) || request.tool_choice.is_some() {
            return Err(CountError::ToolsWithText);
        }
        let counted = self.counted(request, catalog).await?;
        let texter = Texter {
            counter: self.service.as_ref(),
            counted: &counted,
            max_exact_chars: self.settings.max_exact_chars,
        };
        texter.count(&text.joined()).await
    }

    async fn count_message_tokens(
        &self,
        request: &TokenRequest<'_>,
        messages: &[request::Message],
        catalog: &ModelCatalog,
    ) -> Result<usize, CountError> {
        let counted = self.counted(request, catalog).await?;
        let texter = Texter {
            counter: self.service.as_ref(),
            counted: &counted,
            max_exact_chars: self.settings.max_exact_chars,
        };
        let params = messages::message_params(request.model, catalog);
        let mut total = messages::count_messages(&texter, params, messages).await?;
        if request.count_response_tokens == Some(false) {
            let includes_system = messages.iter().any(|message| message.role == "system");
            let extra =
                messages::count_extra(&texter, request.tools, request.tool_choice, includes_system)
                    .await?;
            total = total.checked_add(extra).ok_or(CountError::Overflow)?;
        }
        Ok(total)
    }

    async fn counted(
        &self,
        request: &TokenRequest<'_>,
        catalog: &ModelCatalog,
    ) -> Result<Counted, CountError> {
        let selected = if let Some(tokenizer) = request.custom_tokenizer {
            tokenizer.clone()
        } else {
            let (engine, kind) = self.selector.select(request.model, None).await?;
            SelectedTokenizer::from_selection(engine, kind)
        };
        match selected {
            // an openai handle carries no encoding: LiteLLM re-derives it from the model name
            SelectedTokenizer::OpenAi => {
                let encoding = openai_tokenizer_encoding_name(request.model, catalog);
                Ok(Counted {
                    engine: self.selector.encoding(encoding).await?,
                    chunks: Some(self.settings.chunk_chars),
                })
            }
            SelectedTokenizer::HuggingFace(engine) => Ok(Counted {
                engine,
                chunks: None,
            }),
        }
    }
}
