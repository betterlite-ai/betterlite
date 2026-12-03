use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::env_integer::timeout::RequestTimeout;
use betterlite_config::sections::openai_credentials::Settings as OpenAiCredentialsSettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_lifecycle_call::error::LifecycleFailure;
use betterlite_core::api::responses_lifecycle_write::error::ResponsesLifecycleWriteError;
use betterlite_core::api::responses_write_http::service::ClientSource as WriteClientSource;
use betterlite_core::api::responses_write_http::service::SharedSession;
use betterlite_core::api::vector_store_http_write::error::ClientError;
use betterlite_core::api::vector_store_http_write::service::ClientSource as ReadClientSource;
use betterlite_error::envelope::WireField;
use betterlite_error::error::class_message;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use betterlite_openai::api::responses_shapes::DeleteResponseResult;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::Utc;
use std::collections::BTreeMap;

use crate::routing::simple_shuffle::pick_deployment;
use crate::state::ServerState;

mod read;
mod write;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProviderOperation {
    Get,
    Delete,
    Cancel,
    InputItems,
}

pub(crate) struct ProviderRequest {
    pub(crate) operation: ProviderOperation,
    pub(crate) data: JsonMap,
    pub(crate) logging: LoggingState,
}

pub(crate) enum ProviderBody {
    Response(Box<ResponsesApiResponse>),
    Delete(DeleteResponseResult),
    InputItems(Json),
}

pub(crate) struct ProviderOutcome {
    pub(crate) body: ProviderBody,
    pub(crate) model_id: String,
    pub(crate) api_base: String,
}

// B004's mapped provider exception, as the route renders it
pub(crate) struct ProviderFailure {
    pub(crate) message: String,
    pub(crate) status: u16,
    pub(crate) error_type: WireField,
    pub(crate) param: WireField,
    pub(crate) code: WireField,
}

impl ProviderFailure {
    pub(crate) fn from_lifecycle(failure: &LifecycleFailure) -> Self {
        Self {
            message: failure.message.clone(),
            status: failure.status,
            error_type: failure.kind.clone(),
            param: failure.param.clone(),
            code: failure.code.clone(),
        }
    }

    pub(crate) fn from_write(error: &ResponsesLifecycleWriteError, redactor: &Redactor) -> Self {
        let class = error.error_class(redactor);
        let metadata = class.metadata();
        Self {
            message: class_message(&class),
            status: metadata.status_code,
            error_type: metadata.error_type,
            param: metadata.param,
            code: metadata
                .openai_code
                .map_or(WireField::Null, WireField::Text),
        }
    }

    pub(crate) fn deployment(model: Option<&str>) -> Self {
        let shown = model.unwrap_or("None");
        Self::status(
            400,
            format!("You passed in model={shown}. There are no healthy deployments for this model"),
        )
    }

    pub(crate) fn status(status: u16, message: String) -> Self {
        let error_type = match status {
            401 => "authentication_error",
            403 => "permission_error",
            429 => "rate_limit_error",
            below if below < 500 => "invalid_request_error",
            _ => "internal_server_error",
        };
        Self {
            message,
            status,
            error_type: WireField::Text(error_type.to_owned()),
            param: WireField::Null,
            code: WireField::Text(status.to_string()),
        }
    }
}

#[async_trait]
pub(crate) trait ResponsesProcessor: Send + Sync {
    async fn invoke(
        &self,
        request: ProviderRequest,
    ) -> Result<ProviderOutcome, Box<ProviderFailure>>;
}

// B933's read executor and B1116's write path each ask their own ClientSource trait; one adapter answers both
pub(crate) struct ProxiedSource {
    pub(crate) client: ProxiedClient,
}

impl ReadClientSource for ProxiedSource {
    type Client = ProxiedClient;

    fn client(&self, _ssl_verify: Option<bool>) -> Result<Self::Client, ClientError> {
        Ok(self.client.clone())
    }
}

impl WriteClientSource for ProxiedSource {
    type Client = ProxiedClient;

    fn client(
        &self,
        _ssl_verify: Option<bool>,
        _shared_session: Option<SharedSession>,
    ) -> Result<Self::Client, ClientError> {
        Ok(self.client.clone())
    }
}

pub(crate) struct ServerProcessor {
    state: Arc<ServerState>,
    credentials: OpenAiCredentialsSettings,
    request_timeout: RequestTimeout,
    default_timeout: Duration,
}

impl ServerProcessor {
    pub(crate) fn new(state: &Arc<ServerState>) -> Self {
        let configured = state.config.litellm_settings.request_timeout;
        let request_timeout = RequestTimeout {
            seconds: configured.unwrap_or(RequestTimeout::DEFAULT_SECONDS),
            explicitly_set: configured.is_some(),
        };
        Self {
            state: Arc::clone(state),
            credentials: state.config.sections.openai_credentials.clone(),
            request_timeout,
            default_timeout: Duration::try_from_secs_f64(request_timeout.seconds)
                .unwrap_or_default(),
        }
    }

    fn deployment(&self, model: &str) -> Result<&ChatDeployment, Box<ProviderFailure>> {
        pick_deployment(self.state.executor.as_ref(), model)
            .map_err(|_error| Box::new(ProviderFailure::deployment(Some(model))))
    }

    fn proxied(&self) -> ProxiedSource {
        ProxiedSource {
            client: self.state.shared.client.clone(),
        }
    }

    fn env(redactor: &Redactor) -> PrePostEnv<'_> {
        PrePostEnv {
            debug: DebugSettings::default(),
            globals: GlobalFlags::default(),
            decision: Decision {
                content: false,
                key_info: false,
            },
            redactor,
            log: &TracingSink,
            input_callbacks: &[],
            sentry: None,
            logger_fn: None,
            now: Utc::now().fixed_offset(),
        }
    }
}

#[async_trait]
impl ResponsesProcessor for ServerProcessor {
    async fn invoke(
        &self,
        request: ProviderRequest,
    ) -> Result<ProviderOutcome, Box<ProviderFailure>> {
        let requested = text(&request.data, "model");
        let Some(model) = requested else {
            return Err(Box::new(ProviderFailure::deployment(None)));
        };
        let deployment = self.deployment(&model)?;
        match request.operation {
            ProviderOperation::Get | ProviderOperation::InputItems => {
                read::read(self, request, deployment).await
            }
            ProviderOperation::Delete | ProviderOperation::Cancel => {
                write::write(self, request, deployment).await
            }
        }
    }
}

pub(super) fn text(data: &JsonMap, name: &str) -> Option<String> {
    match data.get(name) {
        Some(JsonValue::String(text)) => Some(text.clone()),
        Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::Array(_)
            | JsonValue::Object(_),
        )
        | None => None,
    }
}

pub(super) fn extra_headers(data: &JsonMap) -> Option<BTreeMap<String, String>> {
    let Some(JsonValue::Object(headers)) = data.get("extra_headers") else {
        return None;
    };
    Some(
        headers
            .iter()
            .filter_map(|(name, value)| match value {
                JsonValue::String(text) => Some((name.clone(), text.clone())),
                JsonValue::Null
                | JsonValue::Bool(_)
                | JsonValue::Number(_)
                | JsonValue::Array(_)
                | JsonValue::Object(_) => None,
            })
            .collect(),
    )
}

pub(super) fn provider_label(deployment: &ChatDeployment) -> String {
    match &deployment.provider {
        Provider::OpenAi { .. } => String::from("openai"),
        Provider::Unsupported { .. } => deployment.litellm_model.split_once('/').map_or_else(
            || String::from("openai"),
            |(label, _model)| label.to_owned(),
        ),
    }
}

pub(super) fn new_redactor() -> Result<Redactor, Box<ProviderFailure>> {
    Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)
        .map_err(|error| Box::new(ProviderFailure::status(500, error.to_string())))
}

pub(super) fn answered(deployment: &ChatDeployment, body: ProviderBody) -> ProviderOutcome {
    ProviderOutcome {
        body,
        model_id: deployment.model_id.clone(),
        api_base: deployment.api_base.clone(),
    }
}
