use crate::batch_listing::{
    convert::{CallMode, CancelAnswer, HiddenParams, cancel_input},
    error::ListingError,
};
use betterlite_config::sections::{Section as _, batch_provider_cancel};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::batch_provider_cancel::{
    BatchProviderCancelInput, CancelBatchCall, service::BatchProviderCancel,
};
use betterlite_secret_managers::secret_lookup::{SecretLookup, live::LiveSecrets};
use std::sync::Arc;
use tokio::sync::Mutex;

use super::transport::Transport;
use super::{GenericError, SessionState, internal};

pub(super) struct Cancellation {
    settings: batch_provider_cancel::Settings,
    secrets: LiveSecrets,
    limits: ApiLimits,
}

impl Cancellation {
    pub(super) fn build(state: &SessionState, limits: ApiLimits) -> Result<Self, GenericError> {
        let settings = batch_provider_cancel::Raw::default()
            .convert(&state.environment)
            .map_err(internal)?;
        let secrets = LiveSecrets {
            lookup: Arc::new(SecretLookup::environment_only()),
            environment: Arc::new(Mutex::new(state.environment.clone())),
        };
        Ok(Self {
            settings,
            secrets,
            limits,
        })
    }

    pub(super) async fn send(
        &self,
        call: CancelBatchCall,
        dispatch: Transport<'_>,
    ) -> Result<String, ListingError> {
        let hidden_params = HiddenParams::new(
            &call.provider.0,
            call.model.as_deref(),
            call.params.api_base.as_deref(),
        );
        let request =
            BatchProviderCancelInput::Cancel(Box::new(cancel_input(call, CallMode::Async)));
        let result = BatchProviderCancel {
            clock: Arc::new(|| 0_i64),
            dispatch,
            limits: self.limits,
            settings: self.settings.clone(),
            secrets: self.secrets.clone(),
        }
        .run(&request)
        .await?;
        serde_json::to_string(&CancelAnswer {
            batch: &result.batch,
            hidden_params,
        })
        .map_err(|source| ListingError::Encode { source })
    }
}
