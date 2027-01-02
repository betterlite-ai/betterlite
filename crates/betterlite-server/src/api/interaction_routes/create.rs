use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_config::env_integer::timeout::RequestTimeout;
use betterlite_core::api::interactions::create::request::{
    InteractionCreateRequest, InteractionEndpoint, InteractionEnvironment,
};
use betterlite_http::interactions::base::Params;
use betterlite_interactions::types::interaction::InteractionInput;
use betterlite_interactions::types::json::Object as InteractionObject;
use betterlite_interactions::types::tools::Tool;
use betterlite_models::model_registration::JsonObject;
use secrecy::SecretString;
use serde::Deserialize;

use super::calls::Failure;

#[derive(Deserialize)]
pub(crate) struct Creation {
    model: Option<String>,
    agent: Option<String>,
    input: Option<InteractionInput>,
    tools: Option<Vec<Tool>>,
    system_instruction: Option<String>,
    generation_config: Option<InteractionObject>,
    stream: Option<bool>,
    store: Option<bool>,
    background: Option<bool>,
    environment: Option<InteractionEnvironment>,
    response_modalities: Option<Vec<String>>,
    response_format: Option<InteractionObject>,
    response_mime_type: Option<String>,
    previous_interaction_id: Option<String>,
    extra_headers: Option<BTreeMap<String, String>>,
    extra_body: Option<Params>,
    timeout: Option<f64>,
    custom_llm_provider: Option<String>,
    api_key: Option<SecretString>,
    api_base: Option<String>,
    #[serde(flatten)]
    kwargs: JsonObject,
}

impl Creation {
    pub(crate) const fn endpoint(&mut self) -> InteractionEndpoint {
        InteractionEndpoint {
            api_base: self.api_base.take(),
            api_key: self.api_key.take(),
        }
    }

    pub(crate) fn request(
        &mut self,
        request_timeout: RequestTimeout,
    ) -> Result<InteractionCreateRequest<'_>, Failure> {
        let timeout = self.timeout.map(Duration::try_from_secs_f64).transpose()?;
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
            extra_headers: self.extra_headers.take().unwrap_or_default(),
            extra_body: self.extra_body.as_ref(),
            timeout,
            request_timeout,
            custom_llm_provider: self.custom_llm_provider.as_deref(),
            kwargs: &self.kwargs,
        })
    }
}
