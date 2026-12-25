mod tests;
use betterlite_config::env_integer::timeout::RequestTimeout;
use betterlite_core::api::interactions::create::request::{
    InteractionCreateRequest, InteractionEnvironment,
};
use betterlite_core::api::interactions::get::InteractionGetRequest;
use betterlite_core::api::interactions::lifecycle::request::InteractionLifecycleRequest;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_http::interactions::base::Params;
use betterlite_interactions::types::{interaction::InteractionInput, json::Object, tools::Tool};
use betterlite_models::decisions::Json;
use betterlite_sdk::call_wrapper::error::{class_name, class_status};
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::{Duration, TryFromFloatSecsError};

#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct Call {
    pub(super) api_base: Option<String>,
    pub(super) api_key: Option<SecretString>,
    pub(super) interaction_id: String,
    pub(super) model: Option<String>,
    pub(super) agent: Option<String>,
    pub(super) input: Option<InteractionInput>,
    pub(super) tools: Option<Vec<Tool>>,
    pub(super) system_instruction: Option<String>,
    pub(super) generation_config: Option<Object>,
    pub(super) stream: Option<bool>,
    pub(super) store: Option<bool>,
    pub(super) background: Option<bool>,
    pub(super) environment: Option<InteractionEnvironment>,
    pub(super) response_modalities: Option<Vec<String>>,
    pub(super) response_format: Option<Object>,
    pub(super) response_mime_type: Option<String>,
    pub(super) previous_interaction_id: Option<String>,
    pub(super) extra_headers: BTreeMap<String, String>,
    pub(super) extra_body: Option<Params>,
    pub(super) timeout: Option<f64>,
    pub(super) custom_llm_provider: Option<String>,
    pub(super) kwargs: IndexMap<String, Json>,
}
impl Call {
    pub(super) fn get(&self) -> Result<InteractionGetRequest<'_>, TryFromFloatSecsError> {
        Ok(InteractionGetRequest {
            interaction_id: &self.interaction_id,
            custom_llm_provider: self.custom_llm_provider.as_deref(),
            extra_headers: self.extra_headers.clone(),
            timeout: self.timeout.map(Duration::try_from_secs_f64).transpose()?,
            kwargs: &self.kwargs,
        })
    }
    pub(super) fn lifecycle(
        &self,
        request_timeout: RequestTimeout,
    ) -> Result<InteractionLifecycleRequest<'_>, TryFromFloatSecsError> {
        let item = self.get()?;
        Ok(InteractionLifecycleRequest {
            interaction_id: item.interaction_id,
            custom_llm_provider: item.custom_llm_provider,
            extra_headers: item.extra_headers,
            timeout: item.timeout,
            request_timeout,
            kwargs: item.kwargs,
        })
    }

    pub(super) fn create(
        &self,
        request_timeout: RequestTimeout,
    ) -> Result<InteractionCreateRequest<'_>, TryFromFloatSecsError> {
        Ok(InteractionCreateRequest {
            model: self.model.as_deref(),
            agent: self.agent.as_deref(),
            input: self.input.as_ref(),
            tools: self.tools.as_deref(),
            system_instruction: self.system_instruction.as_deref(),
            generation_config: self.generation_config.as_ref(),
            stream: self.stream,
            store: self.store,
            background: self.background,
            environment: self.environment.as_ref(),
            response_modalities: self.response_modalities.as_deref(),
            response_format: self.response_format.as_ref(),
            response_mime_type: self.response_mime_type.as_deref(),
            previous_interaction_id: self.previous_interaction_id.as_deref(),
            extra_headers: self.extra_headers.clone(),
            extra_body: self.extra_body.as_ref(),
            timeout: self.timeout.map(Duration::try_from_secs_f64).transpose()?,
            custom_llm_provider: self.custom_llm_provider.as_deref(),
            request_timeout,
            kwargs: &self.kwargs,
        })
    }
}
#[derive(Deserialize, Serialize)]
pub(super) struct ErrorPayload {
    #[serde(rename = "type")]
    pub(super) kind: String,
    pub(super) message: String,
    pub(super) status_code: Option<u16>,
    pub(super) llm_provider: Option<String>,
    pub(super) model: Option<String>,
    #[serde(default)]
    pub(super) headers: BTreeMap<String, String>,
}
impl From<&ErrorClass> for ErrorPayload {
    fn from(class: &ErrorClass) -> Self {
        let metadata = class.metadata();
        let mut headers = BTreeMap::new();
        if let ErrorClass::RateLimit(details) = class {
            headers.clone_from(&details.headers);
        }
        Self {
            kind: class_name(class).to_owned(),
            message: class_message(class),
            status_code: class_status(class),
            llm_provider: metadata.provider,
            model: metadata.model,
            headers,
        }
    }
}
