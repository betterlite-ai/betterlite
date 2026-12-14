use std::collections::BTreeSet;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::presidio_response::wire::ResponseBody;
use betterlite_guardrails::presidio_runtime::PresidioGuard;
use betterlite_guardrails::tool_permission::ToolPermissionGuardrail;
use betterlite_guardrails::tool_permission_responses::success_hook::{
    ResponseFormat, post_call_success_hook,
};
use serde_json::value::to_raw_value;

pub(super) fn post_permission(
    guard: &ToolPermissionGuardrail,
    data: &mut Object,
    body: &mut GuardrailValue,
) -> Result<(), GuardrailFailure> {
    let chat = matches!(body, GuardrailValue::Object(fields) if fields.contains_key("choices"));
    let format = if chat {
        ResponseFormat::OpenAi
    } else {
        ResponseFormat::Anthropic
    };
    post_call_success_hook(guard, data, format, &BTreeSet::new(), body)
}

pub(super) async fn presidio_response(
    guard: &PresidioGuard,
    data: &mut Object,
    body: &mut GuardrailValue,
) -> Result<(), GuardrailFailure> {
    let mut parsed =
        ResponseBody::from_raw(to_raw_value(body).map_err(|error| invalid_response(&error))?)?;
    guard.post_call_success(data, &mut parsed).await?;
    *body =
        serde_json::from_str(parsed.into_raw()?.get()).map_err(|error| invalid_response(&error))?;
    Ok(())
}

fn invalid_response(error: &serde_json::Error) -> GuardrailFailure {
    GuardrailFailure::Http {
        status: 500,
        detail: error.to_string(),
    }
}
