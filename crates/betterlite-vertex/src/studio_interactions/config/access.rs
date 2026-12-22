use std::future::ready;

use betterlite_core::api::interactions::utils::selection::InteractionsProvider;
use betterlite_http::interactions::base::access::{
    AccessFuture, InteractionAccess, ProviderAccess,
};
use betterlite_http::interactions::base::{ErrorClasses, Params, ResponseHeaders};
use tokio::runtime::{Builder, Handle};

use crate::vertex_interactions::error::VertexInteractionsError;
use crate::vertex_interactions::mint::MintAccessToken as _;

use super::GoogleInteractionsConfig;
use super::error::GoogleInteractionError;
use super::params::InteractionParams;

impl GoogleInteractionsConfig {
    async fn vertex_access(
        &self,
        litellm_params: &Params,
    ) -> Result<Option<ProviderAccess>, GoogleInteractionError> {
        let params = InteractionParams::parse(litellm_params)?;
        let vertex = params.vertex();
        let access = self
            .shared
            .mint
            .mint(
                vertex.safe_get_vertex_ai_credentials(&self.shared.vertex),
                vertex.safe_get_vertex_ai_project(&self.shared.vertex),
            )
            .await
            .map_err(VertexInteractionsError::Mint)?;
        Ok(Some(ProviderAccess {
            token: access.token,
            project: access.project,
        }))
    }
}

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
