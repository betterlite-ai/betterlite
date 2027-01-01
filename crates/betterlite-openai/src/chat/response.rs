use std::collections::BTreeMap;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use serde_with::skip_serializing_none;

use crate::chat::ToolCall;

// the hidden param that holds the model the provider answered with, before the restamp to the requested model
pub const PROVIDER_MODEL: &str = "provider_model";
const HIDDEN_PARAMS: &str = "_hidden_params";

#[skip_serializing_none]
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ChatResponse {
    pub id: String,
    pub object: String,
    pub created: u64,
    pub model: String,
    pub choices: Vec<ChatChoice>,
    // LiteLLM answers with zero usage when the provider sends none
    #[serde(default)]
    pub usage: ChatUsage,
    pub system_fingerprint: Option<String>,
    pub service_tier: Option<String>,
    // the top-level ModelResponse keys setattr adds, such as a Cohere reply's citations
    #[serde(flatten, default, skip_deserializing)]
    pub extra: IndexMap<String, Value>,
}

// logprobs pass through as the provider sent them, and provider_specific_fields stays empty for OpenAI
#[skip_serializing_none]
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct ChatChoice {
    pub index: u32,
    pub message: AssistantMessage,
    #[serialize_always]
    pub finish_reason: Option<String>,
    pub logprobs: Option<Value>,
    #[serde(default, skip_deserializing)]
    pub provider_specific_fields: BTreeMap<String, Value>,
}

// annotations and audio are provider data the client reads as sent
#[skip_serializing_none]
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct AssistantMessage {
    pub role: String,
    #[serialize_always]
    pub content: Option<String>,
    pub reasoning_content: Option<String>,
    pub tool_calls: Option<Vec<ToolCall>>,
    pub annotations: Option<Vec<Value>>,
    pub audio: Option<Value>,
    #[serde(skip_serializing)]
    pub refusal: Option<String>,
    #[serde(default, skip_deserializing)]
    pub provider_specific_fields: MessageProviderFields,
}

// LiteLLM moves the provider's refusal here and always writes the key
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct MessageProviderFields {
    pub refusal: Option<String>,
}

#[skip_serializing_none]
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct ChatUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub prompt_tokens_details: Option<BTreeMap<String, Option<u64>>>,
    pub completion_tokens_details: Option<BTreeMap<String, Option<u64>>>,
    // Usage's setattr keys: every usage key LiteLLM does not consume arrives as sent
    #[serde(flatten, default, skip_deserializing)]
    pub passthrough: BTreeMap<String, Value>,
}

impl ChatResponse {
    #[must_use]
    pub fn for_client(mut self, requested_model: Option<&str>) -> Self {
        if let Some(model) = requested_model.filter(|model| !model.is_empty()) {
            model.clone_into(&mut self.model);
        }
        for choice in &mut self.choices {
            choice.message.provider_specific_fields.refusal = choice.message.refusal.take();
        }
        self
    }

    // for_client, keeping the provider's own model in the hidden params whenever the restamp replaced it, since a batch list answer is never restamped
    #[must_use]
    pub fn restamped(self, requested_model: Option<&str>) -> Self {
        let provider_model = self.model.clone();
        let mut reply = self.for_client(requested_model);
        if reply.model != provider_model {
            let hidden = [(PROVIDER_MODEL.to_owned(), Value::String(provider_model))];
            let fields = Value::Object(hidden.into_iter().collect());
            reply.extra.insert(HIDDEN_PARAMS.to_owned(), fields);
        }
        reply
    }

    // convert_to_model_response_object gives each Message the reasoning _extract_reasoning_content found; a choice without one keeps its own
    #[must_use]
    pub fn with_reasoning(mut self, reasoning: Vec<Option<String>>) -> Self {
        for (choice, text) in self.choices.iter_mut().zip(reasoning) {
            if text.is_some() {
                choice.message.reasoning_content = text;
            }
        }
        self
    }
}
