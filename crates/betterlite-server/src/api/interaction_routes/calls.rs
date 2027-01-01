use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::TryFromFloatSecsError;

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::interactions::create::AsyncFailure;
use betterlite_core::api::interactions::get::error::InteractionGetFailureError;
use betterlite_core::api::interactions::lifecycle::error::InteractionLifecycleFailure;
use betterlite_core::api::interactions::utils::selection::InteractionConfigs;
use betterlite_error::error::ErrorClass;
use betterlite_http::interactions::base::clients::HttpClients;
use betterlite_interactions::poll_settings::PollSettingsError;
use betterlite_logging::logging_interactions::completion::BillingError;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_vertex::studio_interactions::config::GoogleInteractionsConfig;
use betterlite_vertex::studio_interactions::config::error::GoogleInteractionError;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use thiserror::Error;

use super::Resources;
use crate::api::responses_routes::provider::bridge::ResponsesBridge;
use crate::app::inference::sdk_hooks::messages::status_class;

pub(crate) type Configs = InteractionConfigs<GoogleInteractionsConfig>;
type CreateFailure = AsyncFailure<Configs, ResponsesBridge>;

#[derive(Debug, Error)]
pub(crate) enum Failure {
    #[error("invalid interaction argument at {0}")]
    Argument(#[source] Box<serde_path_to_error::Error<serde_json::Error>>),
    #[error("timeout must be a non-negative number of seconds")]
    Timeout(#[from] TryFromFloatSecsError),
    #[error(transparent)]
    Create(#[from] CreateFailure),
    #[error(transparent)]
    Get(#[from] Box<InteractionGetFailureError<GoogleInteractionError>>),
    #[error(transparent)]
    Delete(#[from] Box<InteractionLifecycleFailure<GoogleInteractionError, BillingError>>),
    #[error(transparent)]
    Cancel(#[from] Box<InteractionLifecycleFailure<GoogleInteractionError>>),
    #[error("invalid interaction response")]
    Response(#[from] serde_json::Error),
    #[error("invalid interaction polling settings")]
    Poll(#[from] PollSettingsError),
}

impl Failure {
    pub(crate) fn class(&self) -> ErrorClass {
        let argument =
            |message: String| status_class(400, &message).unwrap_or_else(|| plain_error(&message));
        match self {
            Self::Create(error) => error.class.clone(),
            Self::Get(error) => error.class.clone(),
            Self::Cancel(error) => error.class.clone(),
            Self::Delete(error) => error.class.clone(),
            Self::Argument(error) => {
                argument(format!("invalid interaction field {}", error.path()))
            }
            Self::Timeout(_) => argument("invalid interaction field timeout".to_owned()),
            Self::Poll(error) => plain_error(&error.to_string()),
            Self::Response(_) => plain_error(&self.to_string()),
        }
    }
}

pub(crate) fn decode<T>(data: Object) -> Result<T, Failure>
where
    T: DeserializeOwned,
{
    serde_path_to_error::deserialize(JsonValue::Object(data))
        .map_err(|error| Failure::Argument(Box::new(error)))
}

#[derive(Deserialize)]
pub(crate) struct Item {
    pub(crate) interaction_id: String,
    pub(crate) custom_llm_provider: String,
    pub(crate) extra_headers: Option<BTreeMap<String, String>>,
    pub(crate) timeout: Option<f64>,
    #[serde(flatten)]
    pub(crate) kwargs: JsonObject,
}

impl Resources {
    pub(crate) fn clients(&self) -> HttpClients {
        HttpClients::new(
            self.tls.clone(),
            Arc::clone(&self.server.shared.client.policy),
        )
    }
}
