use std::collections::BTreeMap;
use std::sync::Arc;

use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::sdk_hooks::messages::status_class;
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::api::responses_stream_primitives::StreamDurationError;
use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::interactions::create::error::operation::{ClassScope, OperationFailure};
use betterlite_core::api::response_synthetic_events::error::SyntheticEventsError;
use betterlite_core::api::responses_create::bridge::Created;
use betterlite_core::api::responses_create::call::ResponsesCreateCall;
use betterlite_core::api::responses_create_call::error::AsyncCreateError;
use betterlite_core::api::responses_handler::operation::AsyncResponsesOperation;
use betterlite_core::api::responses_handler::streams::{AsyncResponsesAnswer, ResponsesAnswer};
use betterlite_core::api::responses_stream_driver::errors::TransportFailure;
use betterlite_core::api::responses_transform::request::ResponsesRequest;
use betterlite_core::routes::CallType;
use betterlite_error::error::ErrorClass;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use serde_json::Number;

use super::Provider;
use crate::api::responses_routes::continuation;
use crate::api::responses_routes::handler::{placed, projected, provider};
use crate::api::responses_routes::{dispatch, stream};
use crate::server::chat_setup::entry::{RowError, RowInputs};
use crate::state::ServerState;

mod callbacks;
mod events;

pub(crate) struct ResponsesBridge {
    pub(crate) state: Arc<ServerState>,
    pub(crate) limits: ApiLimits,
    pub(crate) rows: Arc<RowInputs>,
    pub(crate) caller: Option<Arc<UserAPIKeyAuth>>,
    pub(crate) callbacks: Arc<OwnedSuccessHandler>,
    pub(crate) failure: Arc<FailureExit>,
}

#[derive(Debug, thiserror::Error)]
#[error("could not initialize Responses logging")]
pub(crate) struct LoggingError(#[source] Box<continuation::ContinuationError>);

#[derive(Debug, thiserror::Error)]
pub(crate) enum BridgedError {
    #[error(transparent)]
    Generic(GenericError),
    #[error(transparent)]
    Resolution(RowError),
    #[error("the bridged call's logging could not start")]
    Logging(#[source] LoggingError),
    #[error(transparent)]
    Create(AsyncCreateError),
    #[error("the Responses answer is not usable")]
    Answer(#[source] serde_json::Error),
    #[error(transparent)]
    Synthetic(SyntheticEventsError),
    #[error("the Responses event stream could not be read")]
    Transport(#[source] TransportFailure),
    #[error(transparent)]
    Duration(#[from] StreamDurationError),
    #[error("the Responses stream sent an error event")]
    Event(ErrorClass),
    #[error(
        "the model answered through the chat bridge, which the interactions bridge does not adapt"
    )]
    Chat,
}

fn wire_fields(request: &ResponsesRequest) -> BTreeMap<String, JsonValue> {
    let mut fields = request.passthrough.clone();
    fields.insert("model".to_owned(), JsonValue::Text(request.model.clone()));
    for (name, value) in [
        ("input", request.input.clone()),
        ("tools", request.tools.clone()),
        ("metadata", request.metadata.clone()),
        (
            "instructions",
            request.instructions.clone().map(JsonValue::Text),
        ),
        ("user", request.user.clone().map(JsonValue::Text)),
        ("stream", request.stream.map(JsonValue::Bool)),
        ("store", request.store.map(JsonValue::Bool)),
        (
            "temperature",
            request.temperature.clone().map(JsonValue::Number),
        ),
        ("top_p", request.top_p.clone().map(JsonValue::Number)),
        (
            "max_output_tokens",
            request
                .max_output_tokens
                .map(|count| JsonValue::Number(Number::from(count))),
        ),
    ] {
        if let Some(sent) = value {
            fields.insert(name.to_owned(), sent);
        }
    }
    fields
}

fn deployment_row(request: &ResponsesRequest) -> (ModelDeployment, JsonObject) {
    let mut params = JsonObject::new();
    params.insert("model".to_owned(), Json::Text(request.model.clone()));
    let mut api_base = None;
    for name in ["api_base", "custom_llm_provider"] {
        if let Some(JsonValue::Text(text)) = request.passthrough.get(name) {
            params.insert(name.to_owned(), Json::Text(text.clone()));
            if name == "api_base" {
                api_base = Some(text.clone());
            }
        }
    }
    let row = ModelDeployment {
        model_name: request.model.clone(),
        litellm_params: LiteLlmParams {
            ssl_verify: None,
            model: Some(request.model.clone()),
            api_base,
            api_key: request.api_key.clone(),
            api_version: None,
            timeout: None,
            stream_timeout: None,
            max_retries: None,
            rpm: None,
            tpm: None,
            weight: None,
        },
        model_info: ModelInfo::default(),
    };
    (row, params)
}

impl ResponsesBridge {
    fn resolve(
        &self,
        request: &ResponsesRequest,
    ) -> Result<(Provider, ResponsesCreateCall), BridgedError> {
        let mut call: ResponsesCreateCall =
            projected(&wire_fields(request)).map_err(BridgedError::Generic)?;
        call.api_key.clone_from(&request.api_key);
        let (row, params) = deployment_row(request);
        let deployment = self
            .rows
            .resolve(&row, &params)
            .map_err(BridgedError::Resolution)?;
        let placed_call = placed(call, &deployment);
        let bridge = provider(
            Arc::clone(&self.state),
            deployment,
            self.caller.as_deref(),
            None,
        )
        .map_err(BridgedError::Generic)?;
        Ok((bridge, placed_call))
    }
}

#[async_trait]
impl AsyncResponsesOperation for ResponsesBridge {
    type Context = ();
    type Error = BridgedError;

    async fn aresponses(
        &self,
        request: &ResponsesRequest,
        (): (),
    ) -> Result<AsyncResponsesAnswer<BridgedError>, BridgedError> {
        let server = &self.state;
        let (bridge, placed_call) = self.resolve(request)?;
        let mut logging =
            continuation::logging(server, &placed_call.model, CallType::Aresponses, None)
                .map_err(|error| BridgedError::Logging(LoggingError(Box::new(error))))?;
        let env = dispatch::environment(server, logging.start_time);
        let mut log = LogContext {
            state: &mut logging,
            env: &env,
        };
        let created = bridge
            .invoke(&placed_call, &mut log)
            .await
            .map_err(BridgedError::Create)?;
        let live = match created {
            Created::Responses(stamped) => {
                return Ok(ResponsesAnswer::Complete(Box::new(stamped.response)));
            }
            Created::Raw(raw) => {
                return serde_json::from_str(raw.get())
                    .map(ResponsesAnswer::Complete)
                    .map_err(BridgedError::Answer);
            }
            Created::Live(live) => *live,
            Created::Synthetic(value) => stream::synthetic(*value)
                .await
                .map_err(BridgedError::Synthetic)?,
            Created::Chat(_) => return Err(BridgedError::Chat),
        };
        let stream = events::live_events(self, bridge, logging, live)?;
        Ok(ResponsesAnswer::Stream(Box::new(stream)))
    }
}

impl OperationFailure for BridgedError {
    fn operation_class(&self, scope: &ClassScope<'_>) -> ErrorClass {
        let status = match self {
            Self::Create(error) => return error.operation_class(scope),
            Self::Generic(error) => return error.class(),
            Self::Event(class) => return class.clone(),
            Self::Resolution(_) => 400,
            Self::Logging(_)
            | Self::Answer(_)
            | Self::Synthetic(_)
            | Self::Transport(_)
            | Self::Duration(_)
            | Self::Chat => 500,
        };
        let text = scope.redactor.redact_string(&self.to_string());
        status_class(status, &text).unwrap_or_else(|| plain_error(&text))
    }
}
