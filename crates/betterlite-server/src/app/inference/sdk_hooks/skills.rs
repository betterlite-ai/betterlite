use std::sync::Arc;

use async_trait::async_trait;
use betterlite_anthropic::response_content::project_response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::messages_chat_output::response::response_message;
use betterlite_core::api::skills::hook::response::HookResponse;
use betterlite_core::api::skills::wiring::request::SKILLS_STATE_KEY;
use betterlite_core::routes::CallType;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_models::call_helpers::finish_reason::map_finish_reason;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::hooks::{DeploymentHook, HookError};
use betterlite_sdk::call_wrapper::error::plain_error;

use crate::app::inference::google_sdk_call::converted;
use crate::proxy_logging::adapters::skills::SkillsHook;

const CALLBACK_NAME: &str = "litellm_skills";

// SkillsInjectionHook as litellm.callbacks holds it: of the deployment hooks it only overrides the success one
pub struct SkillsDeployment {
    pub hook: Arc<SkillsHook>,
}

impl CallbackLogger for SkillsDeployment {
    fn callback_name(&self) -> &str {
        CALLBACK_NAME
    }
}

#[async_trait]
impl DeploymentHook for SkillsDeployment {
    async fn success_deployment_hook(
        &self,
        request_data: &RequestMap,
        response: &Json,
        call_type: Option<CallType>,
    ) -> Result<Option<Json>, HookError> {
        let refused = |class: ErrorClass| HookError::Failed {
            hook: CALLBACK_NAME.to_owned(),
            message: class_message(&class),
        };
        let request: JsonMap = converted(request_data).map_err(refused)?;
        let chat = matches!(call_type, Some(CallType::Acompletion))
            && request.contains_key(SKILLS_STATE_KEY);
        let fields: JsonMap = if chat {
            let record = converted(response).map_err(refused)?;
            let message = response_message(&record, None, None)
                .map_err(|error| refused(plain_error(&error.to_string())))?;
            converted(message).map_err(refused)?
        } else {
            converted(response).map_err(refused)?
        };
        let original = chat.then(|| fields.clone());
        let answered = self
            .hook
            .post_call_success_deployment(&request, HookResponse::Dict(fields))
            .await
            .map_err(|error| HookError::Failed {
                hook: CALLBACK_NAME.to_owned(),
                message: error.to_string(),
            })?;
        match answered {
            None => Ok(None),
            Some(HookResponse::Dict(looped)) if original.as_ref() == Some(&looped) => Ok(None),
            Some(HookResponse::Dict(looped)) if chat => {
                chat_reply(response, looped).map(Some).map_err(refused)
            }
            Some(HookResponse::Dict(looped)) => converted(looped).map(Some).map_err(refused),
            // the loop keeps the shape it was given, so a JSON answer never comes back as a typed object
            Some(HookResponse::Object(_)) => Err(HookError::Failed {
                hook: CALLBACK_NAME.to_owned(),
                message: "the skills loop answered a typed object for a JSON answer".to_owned(),
            }),
        }
    }
}

fn chat_reply(response: &Json, mut looped: JsonMap) -> Result<Json, ErrorClass> {
    let message = project_response(&converted(&looped)?, None)
        .map_err(|error| plain_error(&error.to_string()))?;
    let mut chat: JsonMap = converted(response)?;
    let choice = chat
        .get_mut("choices")
        .and_then(|list| list.get_mut(0))
        .and_then(JsonValue::as_object_mut)
        .ok_or_else(|| plain_error("missing chat choice"))?;
    let assistant = choice
        .get_mut("message")
        .and_then(JsonValue::as_object_mut)
        .ok_or_else(|| plain_error("missing assistant message"))?;
    assistant.insert("content".to_owned(), JsonValue::String(message.content));
    assistant.insert("tool_calls".to_owned(), converted(message.tool_calls)?);
    let reason = looped
        .get("stop_reason")
        .and_then(JsonValue::as_str)
        .unwrap_or("end_turn");
    choice.insert(
        "finish_reason".to_owned(),
        converted(map_finish_reason(reason).reason.as_str())?,
    );
    if let Some(files) = looped.remove("_litellm_generated_files") {
        chat.insert("_litellm_generated_files".to_owned(), files);
    }
    converted(chat)
}
