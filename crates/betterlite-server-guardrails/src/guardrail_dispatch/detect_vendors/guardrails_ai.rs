use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::detect_vendor_error::DetectVendorError;
use betterlite_guardrails::guardrail_selection::gate::GuardrailSelection as _;
use betterlite_guardrails::guardrails_ai_guardrail::error::GuardrailsAiGuardrailError;
use betterlite_guardrails::guardrails_ai_guardrail::{
    GuardrailsAiApiResponse, GuardrailsAiGuardrail, Settings,
};
use betterlite_guardrails::model_armor::decisions::model_response::{
    CallResponse, ModelResponse, extract_content_from_response,
};
use betterlite_guardrails::third_party_init_a::guardrails_ai::GuardrailsAiArgs;
use betterlite_guardrails::tool_permission_requests::header_mutation::record_applied_guardrail;
use betterlite_prompts::message_content::Message;
use betterlite_prompts::message_fields::last_user::{get_last_user_message, set_last_user_message};
use indexmap::IndexMap;

use super::super::scan_vendors::convert;
use super::super::vendor_hook::{HookFuture, SharedEnvironment, VendorHook};
use super::super::{live::LiveGuardrail, ports::ClassPorts};
use super::{
    POST, PRE, hook_identity, hook_logging, hook_post_success, hook_pre_call, response_object,
};

type BuildResult = Result<LiveGuardrail, ClassBuildError>;
type Args = GuardrailsAiArgs;

const COMPLETION_CALL_TYPES: [&str; 2] = ["completion", "acompletion"];
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
struct GuardrailsAiHook {
    name: String,
    guard: GuardrailsAiGuardrail,
    base: GuardrailBase,
}

impl VendorHook for GuardrailsAiHook {
    hook_identity!("GuardrailsAI", PRE | POST);
    hook_pre_call!(this, _key, data, call_type, {
        if let Some((messages, last_user)) = completion_messages(&*data, call_type)? {
            let params = this.base.dynamic_request_body_params(&*data)?;
            let updated = this
                .guard
                .process_input(Some(last_user), &params, call_type)
                .await
                .map_err(guardrails_ai_failure)?;
            if let Some(text) = updated {
                let value: GuardrailValue = convert(&set_last_user_message(&messages, &text))?;
                data.insert("messages".to_owned(), value);
            }
        }
        Ok(())
    });
    hook_post_success!(this, _key, data, response, {
        let base = &this.base;
        if !base.should_run_guardrail(data, GuardrailEventHooks::PostCall, &BTreeSet::new())? {
            return Ok(None);
        }
        if response_object(response) != Some("chat.completion") {
            return Ok(None);
        }
        let model: ModelResponse = convert(response)?;
        let content = extract_content_from_response(&CallResponse::Model(model))
            .map_err(|error| GuardrailFailure::Other(error.to_string()))?;
        if content.is_empty() {
            return Ok(None);
        }
        let params = this.base.dynamic_request_body_params(data)?;
        let ran = this
            .guard
            .async_post_call_success_hook(true, Some(content), &params)
            .await
            .map_err(guardrails_ai_failure)?;
        if ran {
            record_applied_guardrail(data, &this.name);
        }
        Ok(None)
    });
    hook_logging!(this, kwargs, _result, call_type, {
        if let Some((messages, last_user)) = completion_messages(&*kwargs, call_type)? {
            let params = this.base.dynamic_request_body_params(&*kwargs)?;
            let updated = this
                .guard
                .async_logging_hook(Some(last_user), &params, call_type)
                .await
                .map_err(guardrails_ai_failure)?;
            if let Some(text) = updated {
                let value: GuardrailValue = convert(&set_last_user_message(&messages, &text))?;
                kwargs.insert("messages".to_owned(), value);
            }
        }
        Ok(())
    });

    fn own_logging_hook(&self) -> bool {
        true
    }
}
pub(crate) fn build(ports: &ClassPorts, args: &Args, base: &GuardrailBase) -> BuildResult {
    let environment = SharedEnvironment(Arc::clone(&ports.environment));
    let settings = Settings::resolve(
        Some(args.guard_name.clone()),
        args.api_base.clone(),
        args.guardrails_ai_api_input_format,
        &environment,
    )
    .map_err(DetectVendorError::from)?;
    let timeout = match args.timeout {
        Some(seconds) => Duration::try_from_secs_f64(seconds)
            .map_err(|source| DetectVendorError::Timeout("timeout", source))?,
        None => DEFAULT_TIMEOUT,
    };
    let guard = GuardrailsAiGuardrail {
        settings,
        client: ports.client.client.clone(),
        timeout,
    };
    Ok(LiveGuardrail::Vendor(Box::new(GuardrailsAiHook {
        name: args.name.clone(),
        guard,
        base: base.clone(),
    })))
}
fn completion_messages(
    data: &Object,
    call_type: &str,
) -> Result<Option<(Vec<Message>, String)>, GuardrailFailure> {
    if !COMPLETION_CALL_TYPES.contains(&call_type) {
        return Ok(None);
    }
    let Some(raw_messages) = data
        .get("messages")
        .filter(|value| !matches!(value, GuardrailValue::Null))
    else {
        return Ok(None);
    };
    let messages: Vec<Message> = convert(raw_messages)?;
    let Some(last_user) = get_last_user_message(&messages) else {
        return Ok(None);
    };
    Ok(Some((messages, last_user)))
}
fn violation_failure(body: GuardrailValue) -> GuardrailFailure {
    let mut detail = IndexMap::new();
    detail.insert(
        "error".to_owned(),
        GuardrailValue::Text("Violated guardrail policy".to_owned()),
    );
    detail.insert("guardrails_ai_response".to_owned(), body);
    GuardrailFailure::HttpObject {
        status: 400,
        detail,
    }
}
fn guardrails_ai_failure(error: GuardrailsAiGuardrailError) -> GuardrailFailure {
    match error {
        GuardrailsAiGuardrailError::Blocked { response } => {
            let body = convert::<GuardrailsAiApiResponse, GuardrailValue>(&response)
                .unwrap_or(GuardrailValue::Null);
            violation_failure(body)
        }
        GuardrailsAiGuardrailError::PreCallBlocked { response } => {
            let body = serde_json::from_str::<GuardrailValue>(&response)
                .unwrap_or(GuardrailValue::Text(response));
            violation_failure(body)
        }
        other @ (GuardrailsAiGuardrailError::MissingGuardName
        | GuardrailsAiGuardrailError::InvalidApiBase { .. }
        | GuardrailsAiGuardrailError::Timeout { .. }
        | GuardrailsAiGuardrailError::Request { .. }
        | GuardrailsAiGuardrailError::HttpStatus { .. }
        | GuardrailsAiGuardrailError::ResponseTooLarge { .. }
        | GuardrailsAiGuardrailError::ResponseJson { .. }
        | GuardrailsAiGuardrailError::PreCallMissingOutput
        | GuardrailsAiGuardrailError::InvalidUtf8 { .. }) => GuardrailFailure::Http {
            status: other.status_code().as_u16(),
            detail: other.to_string(),
        },
    }
}
