use std::future::ready;

use betterlite_core::api::interactions::utils::selection::InteractionsProvider;
use betterlite_http::interactions::base::access::{
    AccessFuture, InteractionAccess, ProviderAccess,
};
use betterlite_http::interactions::base::{ErrorClasses, Params, ResponseHeaders};
use tokio::runtime::{Builder, Handle};

use super::GoogleInteractionsConfig;
use super::error::GoogleInteractionError;

impl ErrorClasses for GoogleInteractionsConfig {
    type Error = GoogleInteractionError;

    fn get_error_class(
        &self,
        message: &str,
        status_code: u16,
        headers: &ResponseHeaders,
    ) -> GoogleInteractionError {
        match self.provider {
            InteractionsProvider::GoogleAiStudio | InteractionsProvider::VertexAi => {
                GoogleInteractionError::Status {
                    status: status_code,
                    message: message.to_owned(),
                    headers: headers.clone(),
                }
            }
        }
    }
}

impl InteractionAccess for GoogleInteractionsConfig {
    fn access<'call>(
        &'call self,
        litellm_params: &'call Params,
    ) -> AccessFuture<'call, Self::Error> {
        match self.provider {
            InteractionsProvider::GoogleAiStudio => Box::pin(ready::<
                Result<Option<ProviderAccess>, GoogleInteractionError>,
            >(Ok(None))),
            InteractionsProvider::VertexAi => Box::pin(self.vertex_access(litellm_params)),
        }
    }

    fn access_blocking(
        &self,
        litellm_params: &Params,
    ) -> Result<Option<ProviderAccess>, Self::Error> {
        match self.provider {
            InteractionsProvider::GoogleAiStudio => Ok(None),
            InteractionsProvider::VertexAi => {
                if Handle::try_current().is_ok() {
                    return Err(GoogleInteractionError::BlockingInRuntime);
                }
                let runtime = Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(GoogleInteractionError::Runtime)?;
                runtime.block_on(self.vertex_access(litellm_params))
            }
        }
    }
}
