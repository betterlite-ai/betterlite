use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_core::api::messages_chat_call::records::CompletionArguments;
use betterlite_core::api::messages_chat_call::seams::ChatCompletion;
use betterlite_core::api::messages_chat_output::records::ResponseRecord;
use betterlite_core::message_utilities::validators::fix_openai_messages;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_models::decisions::Json as ModelJson;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::{ChatError, ChatExecutor, ChatOutcome};
use betterlite_prompts::arguments::json::{Json, Object};
use serde_json::Value;

use crate::sdk_http::error::SdkHttpError;
use crate::sdk_http::messages_chat_transform_stream::Prefetched;
use crate::sdk_http::wrapper_stream;

use super::support::LITELLM_REQUEST_KEYS;

// litellm.completion behind the handler's port: the composed kwargs, the provider traffic and its answer
pub(super) struct Port<'run> {
    pub(super) executor: &'run ChatExecutor,
    pub(super) deployment: &'run ChatDeployment,
    pub(super) failure: Mutex<Option<UpstreamResponse>>,
}

#[async_trait]
impl ChatCompletion for Port<'_> {
    type Source = Prefetched;
    type Error = SdkHttpError;

    async fn complete(
        &self,
        arguments: &CompletionArguments,
    ) -> Result<ResponseRecord, SdkHttpError> {
        let outcome = self.outcome(&Self::request(arguments)?).await?;
        let value = serde_json::to_value(&outcome.response).map_err(SdkHttpError::Serialize)?;
        serde_json::from_value(value).map_err(|source| {
            SdkHttpError::Invalid(format!("the chat answer is not a message record: {source}"))
        })
    }

    async fn stream(&self, arguments: &CompletionArguments) -> Result<Prefetched, SdkHttpError> {
        let request = Self::request(arguments)?;
        let response = self
            .executor
            .stream(self.deployment, &request)
            .await
            .map_err(|error| self.capture(error))?;
        Ok(Prefetched::from_payloads(
            wrapper_stream::payloads(response).await?,
        ))
    }
}

impl Port<'_> {
    // the chat answer the handler reads: the provider's response beside the traffic it took
    async fn outcome(&self, request: &ChatRequest) -> Result<ChatOutcome, SdkHttpError> {
        self.executor
            .send(self.deployment, request)
            .await
            .map_err(|error| self.capture(error))
    }

    // litellm.completion reads its own kwargs before the provider transform writes the body
    fn request(arguments: &CompletionArguments) -> Result<ChatRequest, SdkHttpError> {
        let mut fields: Object = arguments.fields.clone();
        fields.retain(|name, _value| !LITELLM_REQUEST_KEYS.contains(&name.as_str()));
        let mut body = serde_json::to_value(&fields).map_err(SdkHttpError::Serialize)?;
        if let Some(Json::List(messages)) = fields.get("messages") {
            // litellm.completion strips null message fields before the provider body is written
            let given: Vec<ModelJson> = messages.iter().map(ModelJson::from).collect();
            let fixed = fix_openai_messages(&given)
                .map_err(|error| SdkHttpError::Invalid(error.to_string()))?;
            let cleaned = serde_json::to_value(&fixed).map_err(SdkHttpError::Serialize)?;
            if let Value::Object(object) = &mut body {
                object.insert(String::from("messages"), cleaned);
            }
        }
        let encoded = serde_json::to_vec(&body).map_err(SdkHttpError::Serialize)?;
        ChatRequest::parse(&encoded).map_err(|source| SdkHttpError::ChatParse(Box::new(source)))
    }

    // A provider answer is what the caller sees, so the port keeps it for the outcome
    fn capture(&self, error: ChatError) -> SdkHttpError {
        match error {
            ChatError::Provider { response } => {
                *self.failure.lock().unwrap_or_else(PoisonError::into_inner) = Some(*response);
                SdkHttpError::Invalid(String::from("the provider refused the completion"))
            }
            other @ (ChatError::UnknownModel { .. }
            | ChatError::UnknownProvider { .. }
            | ChatError::Request { .. }
            | ChatError::Streaming
            | ChatError::UnsupportedProvider { .. }
            | ChatError::MissingApiKey
            | ChatError::Timeout
            | ChatError::Encode { .. }
            | ChatError::Decode { .. }
            | ChatError::TooLarge
            | ChatError::Http { .. }) => SdkHttpError::Chat(Box::new(other)),
        }
    }
}
