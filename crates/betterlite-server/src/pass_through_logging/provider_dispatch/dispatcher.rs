use betterlite_logging::passthrough_logging_state::dispatch::PassThroughLoggingKwargs;
use betterlite_logging::passthrough_logging_state::response::PassThroughResponse;

use super::branch::select_provider_branch;
use super::error::ProviderLogError;
use super::handlers::ProviderLogHandlers;
use super::input::ProviderLogInput;

// LiteLLM's return_dict: the response object the selected handler logged, and the kwargs it left behind.
pub struct NormalizedPassthroughPayload {
    // ast-grep-ignore: no-long-names - LiteLLM's return_dict key
    pub standard_logging_response_object: Option<PassThroughResponse>,
    pub kwargs: PassThroughLoggingKwargs,
}

pub struct ProviderLogDispatcher {
    handlers: ProviderLogHandlers,
}

impl ProviderLogDispatcher {
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B3606's fixed constructor name
    pub const fn new(handlers: ProviderLogHandlers) -> Self {
        Self { handlers }
    }

    // ast-grep-ignore: no-long-names - LiteLLM's method name
    pub async fn normalize_llm_passthrough_logging_payload(
        &self,
        input: ProviderLogInput<'_>,
    ) -> Result<NormalizedPassthroughPayload, ProviderLogError> {
        let Some(branch) = select_provider_branch(input.url_route, input.custom_llm_provider)
        else {
            return Ok(NormalizedPassthroughPayload {
                // ast-grep-ignore: no-long-names - LiteLLM's return_dict key
                standard_logging_response_object: None,
                kwargs: input.kwargs,
            });
        };
        let handler = self.handlers.handler(branch);
        let outcome = handler.handle(input).await?;
        Ok(NormalizedPassthroughPayload {
            // ast-grep-ignore: no-long-names - LiteLLM's return_dict key
            standard_logging_response_object: outcome.result,
            kwargs: outcome.kwargs,
        })
    }
}
