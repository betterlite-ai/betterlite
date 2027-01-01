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

use betterlite_models::source::{CatalogSnapshot, CatalogStore};

use crate::engine::limits::CountingService;
use crate::engine::selection::Selector;
use crate::selection::openai_tokenizer_encoding_name;

use error::CountError;
use request::{SelectedTokenizer, TokenRequest};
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
        let (tokens, _) = self.count_with_engine(request).await?;
        Ok(tokens)
    }

    // The proxy checks disable_token_counter before requesting the engine for media in the same call.
    pub async fn count_with_engine(
        &self,
        request: &TokenRequest<'_>,
    ) -> Result<(usize, Counted), CountError> {
        let snapshot = self.model_cost.load();
        match (request.text, request.messages) {
            (Some(_), Some(_)) => Err(CountError::TextAndMessages),
            (None, None) => Err(CountError::MissingInput),
            (Some(text), None) => {
                if request.tools.is_some_and(|tools| !tools.is_empty())
                    || request.tool_choice.is_some()
                {
                    return Err(CountError::ToolsWithText);
                }
                let counted = self.counted(request, &snapshot).await?;
                let total = self.texter(&counted).count(&text.joined()).await?;
                Ok((total, counted))
            }
            (None, Some(messages)) => {
                let counted = self.counted(request, &snapshot).await?;
                let texter = self.texter(&counted);
                let params = messages::message_params(request.model, &snapshot.catalog);
                let mut total = messages::count_messages(&texter, params, messages).await?;
                if request.count_response_tokens == Some(false) {
                    let includes_system = messages.iter().any(|message| message.role == "system");
                    let extra = messages::count_extra(
                        &texter,
                        request.tools,
                        request.tool_choice,
                        includes_system,
                    )
                    .await?;
                    total = total.checked_add(extra).ok_or(CountError::Overflow)?;
                }
                Ok((total, counted))
            }
        }
    }

    #[must_use]
    pub fn texter<'call>(&'call self, counted: &'call Counted) -> Texter<'call> {
        Texter {
            counter: self.service.as_ref(),
            counted,
            max_exact_chars: self.settings.max_exact_chars,
        }
    }

    async fn counted(
        &self,
        request: &TokenRequest<'_>,
        snapshot: &Arc<CatalogSnapshot>,
    ) -> Result<Counted, CountError> {
        let selected = if let Some(tokenizer) = request.custom_tokenizer {
            tokenizer.clone()
        } else {
            let (engine, kind) = self.selector.select_from(request.model, snapshot).await?;
            SelectedTokenizer::from_selection(engine, kind)
        };
        match selected {
            // an openai handle carries no encoding: LiteLLM re-derives it from the model name
            SelectedTokenizer::OpenAi => {
                let encoding = openai_tokenizer_encoding_name(request.model, &snapshot.catalog);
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
