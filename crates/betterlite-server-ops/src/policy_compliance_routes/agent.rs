use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::custom_code::config::CustomCodeGuardrailParams;
use betterlite_guardrails::custom_code::error::CustomCodeApplyError;
use betterlite_guardrails::custom_code::inputs::CustomCodeInputs;
use betterlite_guardrails::custom_code::{
    CustomCodeGuardrail,
    // ast-grep-ignore: no-long-names - B3803's sandbox program
    RESPONSE_REJECTION_GUARDRAIL_CODE as REJECTION_CODE,
};
use betterlite_guardrails::generic_guardrail_contracts::{GuardrailInputType, GuardrailMessage};
use betterlite_guardrails::guardrail_base::contract::GuardrailContract;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::ChatRequest;
use betterlite_server_guardrails::guardrails::chat_guardrail_translation::rewrites::{
    process_output_response, response::ChatResponse,
};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_with::{apply, rust::double_option};
use tokio::sync::OnceCell;

use super::apply::{ApplyPoliciesResult, GuardrailErrorEntry};
use super::error::ComplianceFailure;
use super::routes::ComplianceState;

const REJECTION: &str = "response_rejection";

pub mod response;
use response::{Choice, Usage};

// B004's client projection would drop explicit nulls and supply absent usage fields.
#[apply(Option<Option<_>> => #[serde(default, with = "double_option", skip_serializing_if = "Option::is_none")])]
#[derive(Deserialize, Serialize)]
pub struct AgentResponse {
    pub id: Option<Option<String>>,
    pub object: Option<Option<String>>,
    pub created: Option<Option<u64>>,
    pub model: Option<Option<String>>,
    pub choices: Vec<Choice>,
    pub usage: Option<Option<Usage>>,
    pub system_fingerprint: Option<Option<String>>,
    pub service_tier: Option<Option<String>>,
    // Providers can add model-specific fields outside the chat completion schema.
    #[serde(flatten)]
    pub passthrough: JsonObject,
}

#[async_trait]
pub trait AgentChat: Send + Sync {
    async fn complete(
        &self,
        request: ChatRequest,
        principal: &Principal,
    ) -> Result<AgentResponse, ComplianceFailure>;
}

#[derive(Serialize)]
struct ChatBody<'body> {
    model: &'body str,
    messages: &'body [GuardrailMessage],
    stream: bool,
    #[serde(skip_serializing_if = "Object::is_empty")]
    metadata: &'body Object,
}

pub fn chat_body_from_inputs(
    inputs: &GuardrailApiInputs,
    agent_id: &str,
    request_data: &Object,
) -> Result<ChatRequest, serde_json::Error> {
    let fallback;
    let messages = match inputs.structured_messages.as_deref() {
        Some(rows) if !rows.is_empty() => rows,
        Some(_) | None => {
            let text = match inputs.texts.as_deref() {
                Some(texts) if !texts.is_empty() => texts.join("\n"),
                Some(_) | None => "Hello".to_owned(),
            };
            fallback = [GuardrailMessage {
                role: "user".to_owned(),
                extra: Object::from([("content".to_owned(), GuardrailValue::Text(text))]),
            }];
            &fallback
        }
    };
    serde_json::from_value(serde_json::to_value(ChatBody {
        model: agent_id,
        messages,
        stream: false,
        metadata: request_data,
    })?)
}

struct Rejection(CustomCodeGuardrail);

impl GuardrailContract for Rejection {
    async fn apply_guardrail(
        &self,
        inputs: GuardrailApiInputs,
        request_data: &mut Object,
        input_type: GuardrailInputType,
        _logging_obj: Option<&mut GuardrailLogTarget>,
    ) -> Result<GuardrailApiInputs, GuardrailFailure> {
        let mut extra = Object::new();
        if let Some(model) = &inputs.model {
            extra.insert("model".to_owned(), GuardrailValue::Text(model.clone()));
        }
        let custom = CustomCodeInputs {
            texts: inputs.texts,
            images: inputs.images,
            tool_calls: inputs.tool_calls,
            extra,
        };
        let checked = self
            .0
            .apply_guardrail(custom, request_data, input_type)
            .await
            .map_err(|error| scan_failure(&error))?;
        Ok(GuardrailApiInputs {
            texts: checked.texts,
            images: checked.images,
            tool_calls: checked.tool_calls,
            ..inputs
        })
    }
}

fn scan_failure(error: &CustomCodeApplyError) -> GuardrailFailure {
    let (Some(status), Some(detail)) = (error.status_code(), error.block_detail()) else {
        return GuardrailFailure::Other(error.to_string());
    };
    GuardrailFailure::HttpObject {
        status: status.as_u16(),
        detail: IndexMap::from([
            (
                "error".to_owned(),
                GuardrailValue::Text(detail.error.to_owned()),
            ),
            (
                "guardrail".to_owned(),
                GuardrailValue::Text(detail.guardrail.to_owned()),
            ),
            (
                "detection_info".to_owned(),
                GuardrailValue::Object(detail.detection_info.clone()),
            ),
        ]),
    }
}

pub(super) fn rejection_message(failure: &GuardrailFailure) -> String {
    if let GuardrailFailure::HttpObject { detail, .. } = failure
        && let Some(GuardrailValue::Text(message)) = detail.get("error")
    {
        return message.clone();
    }
    failure.to_string()
}

#[derive(Default)]
pub(super) struct AgentBatch {
    rejection: OnceCell<Rejection>,
}

impl AgentBatch {
    pub(super) async fn run(
        &self,
        state: &ComplianceState,
        principal: &Principal,
        request: ChatRequest,
        item: &mut ApplyPoliciesResult,
    ) -> Result<AgentResponse, ComplianceFailure> {
        let mut answer = state.chat.complete(request, principal).await?;
        answer.passthrough.shift_remove("_hidden_params");
        let guard = self
            .rejection
            .get_or_try_init(|| build_rejection(state))
            .await?;
        let read_back =
            serde_json::to_value(&answer).and_then(serde_json::from_value::<ChatResponse>);
        let rejection = match read_back {
            Err(error) => Some(error.to_string()),
            Ok(mut response) => process_output_response(&mut response, guard, principal)
                .await
                .err()
                .as_ref()
                .map(rejection_message),
        };
        if let Some(message) = rejection {
            item.guardrail_errors.push(GuardrailErrorEntry {
                guardrail_name: REJECTION.to_owned(),
                message,
            });
        }
        Ok(answer)
    }
}

async fn build_rejection(state: &ComplianceState) -> Result<Rejection, ComplianceFailure> {
    let host = Arc::clone(&state.host);
    let clock = state.code_clock;
    // Loading the sandbox waits synchronously for its worker.
    state
        .tracker
        .spawn_blocking(move || {
            let params = CustomCodeGuardrailParams {
                custom_code: Some(REJECTION_CODE.to_owned()),
                guardrail_name: Some(REJECTION.to_owned()),
                timeout: None,
            };
            CustomCodeGuardrail::new(params, host, clock)
        })
        .await?
        .map(Rejection)
        .map_err(|source| ComplianceFailure::Guardrail(Box::new(source)))
}
