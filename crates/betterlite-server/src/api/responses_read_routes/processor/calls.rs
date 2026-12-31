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
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_redact::secret::Redactor;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;

use super::{
    ProviderFailure, ProviderOperation, ProviderReply, ProviderRequest, ProxiedSource, read, write,
};
use crate::app::inference::router_routing::failure::wire_text;
use crate::state::ServerState;

// a provider call's failure as the router sees it: the exception's class and the provider's response headers
pub(crate) struct ProviderCallFailure {
    pub(crate) class: ErrorClass,
    pub(crate) headers: Option<Box<ResponseHeaders>>,
}

impl ProviderCallFailure {
    // exception_type() maps the read handler's BaseLLMException again, since LifecycleFailure keeps only the class name and the router's retry policy reads the family
    pub(crate) fn from_lifecycle(
        failure: &LifecycleFailure,
        provider: &str,
        redactor: &Redactor,
    ) -> Self {
        let LifecycleError::Read(read_error) = &failure.error else {
            return Self::api(ProviderFailure::from_lifecycle(failure), None);
        };
        let ReadError::Provider(raised) = read_error.as_ref() else {
            return Self::api(ProviderFailure::from_lifecycle(failure), None);
        };
        let raw = RawException {
            model: String::new(),
            custom_llm_provider: provider.to_owned(),
            error_str: raised.message.clone(),
            status_code: Some(raised.status_code),
            status_code_is_synthesized: raised.status_code_is_synthesized,
            message: Some(raised.message.clone()),
            body: None,
            exception_type: String::from("BaseLLMException"),
        };
        Self {
            class: dispatch(&DispatchInput::Raw(Box::new(raw)), redactor),
            headers: Some(Box::new(ResponseHeaders::from(&raised.headers))),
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

// litellm.aget_responses and its siblings once a deployment is known; the router's executors run them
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
        request: ProviderRequest,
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
