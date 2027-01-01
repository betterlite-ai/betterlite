use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::env_integer::timeout::RequestTimeout;
use betterlite_config::sections::openai_credentials::Settings as OpenAiCredentialsSettings;
use betterlite_core::api::responses_lifecycle_call::error::{LifecycleError, LifecycleFailure};
use betterlite_core::api::responses_read_http::error::ReadError;
use betterlite_error::dispatch::{DispatchInput, RawException, dispatch};
use betterlite_error::error::details::ApiDetails;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_redact::secret::Redactor;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;

use super::{
    ProviderFailure, ProviderOperation, ProviderReply, ProviderRequest, ProxiedSource, read, write,
};
use crate::app::inference::router_routing::failure::wire_text;
use crate::state::ServerState;

// BaseLLMException.headers holds the provider's header text, so a value that is not text is no header
pub(super) fn provider_headers(headers: &BTreeMap<String, Json>) -> Box<ResponseHeaders> {
    Box::new(
        headers
            .iter()
            .filter_map(|(name, value)| match value {
                Json::Text(held) => Some((name.clone(), held.clone())),
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
                    None
                }
            })
            .collect(),
    )
}

// a provider call's failure as the router sees it: the exception's class and the provider's response headers
pub(crate) struct ProviderCallFailure {
    pub(crate) class: ErrorClass,
    pub(crate) headers: Option<Box<ResponseHeaders>>,
}

impl ProviderCallFailure {
    // exception_type() maps the handler's BaseLLMException or the local ValueError again, since LifecycleFailure keeps only the class name and the router's retry policy reads the family
    pub(crate) fn from_lifecycle(
        failure: &LifecycleFailure,
        provider: &str,
        redactor: &Redactor,
    ) -> Self {
        let raised = if let LifecycleError::Read(read_error) = &failure.error
            && let ReadError::Provider(raised) = read_error.as_ref()
        {
            Some(raised)
        } else {
            None
        };
        let exception_type = if raised.is_some() {
            "BaseLLMException"
        } else {
            "ValueError"
        };
        let raw = RawException {
            model: String::new(),
            custom_llm_provider: provider.to_owned(),
            error_str: raised.map_or_else(
                || failure.error.to_string(),
                |provider_error| provider_error.message.clone(),
            ),
            status_code: raised.map(|provider_error| provider_error.status_code),
            status_code_is_synthesized: raised
                .is_some_and(|provider_error| provider_error.status_code_is_synthesized),
            message: raised.map(|provider_error| provider_error.message.clone()),
            body: None,
            exception_type: exception_type.to_owned(),
        };
        Self {
            class: dispatch(&DispatchInput::Raw(Box::new(raw)), redactor),
            headers: raised.map(|provider_error| provider_headers(&provider_error.headers)),
        }
    }

    // openai.APIError as the provider raised it: the status and the body's type, param and code
    pub(crate) fn api(failure: ProviderFailure, headers: Option<Box<ResponseHeaders>>) -> Self {
        let ProviderFailure {
            message,
            status,
            error_type,
            param,
            code,
        } = failure;
        let context = ErrorContext {
            message,
            model: None,
            provider: None,
            max_retries: None,
            num_retries: None,
            body_type: wire_text(error_type),
            body_param: wire_text(param),
            body_code: wire_text(code),
        };
        let class = ErrorClass::Api(Box::new(ApiDetails { context, status }));
        Self { class, headers }
    }
}

pub(crate) struct ProviderCalls {
    client: ProxiedClient,
    pub(super) redactor: Arc<Redactor>,
    pub(super) credentials: OpenAiCredentialsSettings,
    pub(super) request_timeout: RequestTimeout,
    pub(super) default_timeout: Duration,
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

    pub(super) fn proxied(&self) -> ProxiedSource {
        ProxiedSource {
            client: self.client.clone(),
        }
    }

    pub(crate) async fn call(
        &self,
        request: ProviderRequest<'_>,
        deployment: &ChatDeployment,
    ) -> Result<ProviderReply, Box<ProviderCallFailure>> {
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
