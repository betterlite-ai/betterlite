use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::env_integer::timeout::RequestTimeout;
use betterlite_config::sections::openai_credentials::Settings as OpenAiCredentialsSettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_lifecycle_call::error::{LifecycleError, LifecycleFailure};
use betterlite_core::api::responses_read_http::error::ReadError;
use betterlite_core::api::responses_write_http::service::ClientSource as WriteClientSource;
use betterlite_core::api::responses_write_http::service::SharedSession;
use betterlite_core::api::vector_store_http_write::error::ClientError;
use betterlite_core::api::vector_store_http_write::service::ClientSource as ReadClientSource;
use betterlite_error::envelope::WireField;
use betterlite_error::error::{ErrorClass, class_message};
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
use betterlite_redact::secret::Redactor;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use chrono::Utc;
use std::collections::BTreeMap;

use crate::pre_call::route_type::RouteType;
use crate::state::ServerState;

mod read;
mod routed;
mod write;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProviderOperation {
    Get,
    Delete,
    Cancel,
    InputItems,
}

impl ProviderOperation {
    pub(crate) const ALL: [Self; 4] = [Self::Get, Self::Delete, Self::Cancel, Self::InputItems];

    // the route type the endpoint hands route_request, which is also the router's call type
    pub(crate) const fn route_type(self) -> RouteType {
        match self {
            Self::Get => RouteType::GetResponses,
            Self::Delete => RouteType::DeleteResponses,
            Self::Cancel => RouteType::CancelResponses,
            Self::InputItems => RouteType::ListInputItems,
        }
    }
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
    // the answer's _hidden_params, which get_custom_headers reads
    pub(crate) hidden: JsonMap,
}

pub(crate) struct ProviderFailure {
    pub(crate) message: String,
    pub(crate) status: u16,
    pub(crate) error_type: WireField,
    pub(crate) param: WireField,
    pub(crate) code: WireField,
    // the provider's response headers, when a provider answered the failure
    pub(crate) headers: Option<Box<ResponseHeaders>>,
}

impl ProviderFailure {
    pub(crate) fn from_lifecycle(failure: &LifecycleFailure) -> Self {
        let headers = if let LifecycleError::Read(read) = &failure.error
            && let ReadError::Provider(provider) = read.as_ref()
        {
            Some(Box::new(ResponseHeaders::from(&provider.headers)))
        } else {
            None
        };
        Self {
            message: failure.message.clone(),
            status: failure.status,
            error_type: failure.kind.clone(),
            param: failure.param.clone(),
            code: failure.code.clone(),
            headers,
        }
    }

    pub(crate) fn from_class(class: &ErrorClass, headers: Option<Box<ResponseHeaders>>) -> Self {
        let metadata = class.metadata();
        Self {
            message: class_message(class),
            status: metadata.status_code,
            error_type: metadata.error_type,
            param: metadata.param,
            code: metadata
                .openai_code
                .map_or(WireField::Null, WireField::Text),
            headers,
        }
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
            headers: None,
        }
    }
}

#[async_trait]
pub(crate) trait ResponsesProcessor: Send + Sync {
    // the provider's answer, or the route's failure answer
    async fn invoke(
        &self,
        operation: ProviderOperation,
        data: JsonMap,
        auth: &UserAPIKeyAuth,
    ) -> Result<ProviderOutcome, Box<Response>>;
}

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

// the route's processor: route_request over the router's call types, a failure through _handle_llm_api_exception
pub(crate) struct ServerProcessor {
    pub(crate) state: Arc<ServerState>,
}

impl ServerProcessor {
    pub(crate) fn env(redactor: &Redactor) -> PrePostEnv<'_> {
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

// litellm.aget_responses and its siblings once a deployment is known; the router's executors run them
pub(crate) struct ProviderCalls {
    client: ProxiedClient,
    redactor: Arc<Redactor>,
    credentials: OpenAiCredentialsSettings,
    request_timeout: RequestTimeout,
    default_timeout: Duration,
}

impl ProviderCalls {
    pub(crate) fn new(state: &ServerState) -> Self {
        let configured = state.config.litellm_settings.request_timeout;
        let request_timeout = RequestTimeout {
            seconds: configured.unwrap_or(RequestTimeout::DEFAULT_SECONDS),
            explicitly_set: configured.is_some(),
        };
        Self {
            client: state.shared.client.clone(),
            redactor: Arc::clone(&state.redactor),
            credentials: state.config.sections.openai_credentials.clone(),
            request_timeout,
            default_timeout: Duration::try_from_secs_f64(request_timeout.seconds)
                .unwrap_or_default(),
        }
    }

    fn proxied(&self) -> ProxiedSource {
        ProxiedSource {
            client: self.client.clone(),
        }
    }

    pub(crate) async fn call(
        &self,
        request: ProviderRequest,
        deployment: &ChatDeployment,
    ) -> Result<ProviderBody, Box<ProviderFailure>> {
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
    let value = data.get(name);
    let text = value.and_then(string_value);
    text.map(str::to_owned)
}

fn string_value(value: &JsonValue) -> Option<&str> {
    match value {
        JsonValue::String(text) => Some(text),
        JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::Array(_)
        | JsonValue::Object(_) => None,
    }
}

pub(super) fn extra_headers(data: &JsonMap) -> Option<BTreeMap<String, String>> {
    let Some(JsonValue::Object(headers)) = data.get("extra_headers") else {
        return None;
    };
    Some(
        headers
            .iter()
            .filter_map(|(name, value)| {
                string_value(value).map(|text| (name.clone(), text.to_owned()))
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
