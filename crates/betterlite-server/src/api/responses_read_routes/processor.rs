use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_id_security::error::ResponsesIdSecurityError;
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
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use betterlite_openai::api::responses_shapes::DeleteResponseResult;
use betterlite_openai::chat::deployment::{ChatDeployment, Provider};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use chrono::Utc;
use indexmap::IndexMap;
use std::collections::BTreeMap;

use crate::api::llm_api_exception::{
    FailureCall, LlmApiFailure, handle_llm_api_exception, logged_model_id,
};
use crate::api::responses_read_routes::error::{denial_response, pre_call_failure};
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::handler_hooks::logging::RequestLog;
use crate::app::inference::router_calls::router_calls;
use crate::pre_call::failure::PreCallError;
use crate::pre_call::route_type::RouteType;
use crate::state::ServerState;

pub(crate) mod calls;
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

    pub(crate) const fn route_type(self) -> RouteType {
        match self {
            Self::Get => RouteType::GetResponses,
            Self::Delete => RouteType::DeleteResponses,
            Self::Cancel => RouteType::CancelResponses,
            Self::InputItems => RouteType::ListInputItems,
        }
    }
}

pub(crate) struct ProviderRequest<'call> {
    pub(crate) operation: ProviderOperation,
    pub(crate) data: JsonMap,
    pub(crate) logging: &'call mut LoggingState,
    // the request's own logging object, which the read's update is written to before the provider call
    pub(crate) handle: Option<&'call LoggingHandle>,
    // the router's litellm_metadata, whose model_info.id the retrieved response's id is re-encoded with
    pub(crate) litellm_metadata: Option<IndexMap<String, Json>>,
}

// the provider's answer with the processed headers LiteLLM keeps as _hidden_params.additional_headers
pub(crate) type ProviderReply = (ProviderBody, AdditionalHeaders);

pub(crate) enum ProviderBody {
    Response(Box<ResponsesApiResponse>),
    Delete(DeleteResponseResult),
    InputItems(Json),
}

pub(crate) struct ProviderOutcome {
    pub(crate) body: ProviderBody,
    pub(crate) model_id: String,
    pub(crate) api_base: String,
    pub(crate) hidden: JsonMap,
}

pub(crate) struct ProviderFailure {
    pub(crate) message: String,
    pub(crate) status: u16,
    pub(crate) error_type: WireField,
    pub(crate) param: WireField,
    pub(crate) code: WireField,
}

impl ProviderFailure {
    pub(crate) fn from_class(class: &ErrorClass) -> Self {
        let metadata = class.metadata();
        Self {
            message: class_message(class),
            status: metadata.status_code,
            error_type: metadata.error_type,
            param: metadata.param,
            code: metadata
                .openai_code
                .map_or(WireField::Null, WireField::Text),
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
        }
    }
}

#[async_trait]
pub(crate) trait ResponsesProcessor: Send + Sync {
    async fn invoke(
        &self,
        operation: ProviderOperation,
        data: JsonMap,
        auth: &UserAPIKeyAuth,
        logging: &Arc<Mutex<LoggingState>>,
    ) -> Result<ProviderOutcome, LlmApiFailure>;

    // a pre-call refusal is the HTTPException the route's handler catches before any logging object is shared
    async fn rejected(&self, error: PreCallError, _auth: &UserAPIKeyAuth) -> Response {
        pre_call_failure(error)
    }

    // the id security denial is raised in async_pre_call_hook, after the request's logging object exists, so the route's failure step runs on it
    async fn denied(
        &self,
        error: ResponsesIdSecurityError,
        data: JsonMap,
        _auth: &UserAPIKeyAuth,
        _logging: Arc<Mutex<LoggingState>>,
    ) -> Response {
        let call_id = data.get("litellm_call_id").and_then(JsonValue::as_str);
        denial_response(error.to_string(), error.status_code(), call_id)
    }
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

    // _handle_llm_api_exception over self.data, the call id and the request's logging object, which rides in the data
    pub(super) async fn failed(
        state: &Arc<ServerState>,
        failure: LlmApiFailure,
        data: JsonMap,
        auth: &UserAPIKeyAuth,
        logging: Option<&RequestLog>,
    ) -> Response {
        let call_id = data
            .get("litellm_call_id")
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
        let model_id = logging.and_then(|shared| {
            logged_model_id(&shared.state.lock().unwrap_or_else(PoisonError::into_inner))
        });
        let exit = router_calls(state).ok().map(|calls| calls.realtime_failure);
        let call = FailureCall {
            key: auth,
            data,
            call_id: call_id.as_deref(),
            model_id: model_id.as_deref(),
            version: Some(env!("CARGO_PKG_VERSION")),
            redactor: &state.redactor,
            notices: &state.proxy_diagnostics.notices,
            timing: state.config.sections.detailed_timing,
            logging: logging
                .zip(exit)
                .map(|(shared, failures)| shared.failure_logging(&failures)),
        };
        let sections = &state.config.sections;
        handle_llm_api_exception(failure, call, &state.shared.proxy_logging)
            .await
            .response(sections.error_body_call_id.include_call_id_in_error_body)
    }
}

// the caller's own metadata dictionary, which the logging object keeps apart from the router's litellm_metadata
pub(super) fn caller_metadata(data: &JsonMap) -> Option<IndexMap<String, Json>> {
    match data.get("metadata") {
        Some(found) if found.is_object() => converted(found).ok(),
        Some(_) | None => None,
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
