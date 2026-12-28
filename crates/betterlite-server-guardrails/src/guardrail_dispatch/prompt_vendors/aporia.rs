use std::sync::Arc;

use betterlite_guardrails::aporia_guardrail::error::AporiaGuardrailError;
use betterlite_guardrails::aporia_guardrail::{AporiaGuardrail, ModerationGate, Settings};
use betterlite_guardrails::generic_guardrail_contracts::GuardrailMessage;
use betterlite_guardrails::guardrail_selection::error::GuardrailSelectionError;
use betterlite_guardrails::guardrail_selection::gate::GuardrailSelection as _;
use betterlite_guardrails::third_party_init_a::aporia::AporiaArgs;
use betterlite_http::proxy::ProxiedClient;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;

use super::{
    ClassBuildError, ClassPorts, DEFAULT_TIMEOUT, DuringCall, GuardrailBase, GuardrailFailure,
    GuardrailValue, HookFuture, LiveGuardrail, MOD, Object, POST, PostCall, PromptVendorError,
    SharedEnvironment, UserAPIKeyAuth, VendorHook, convert, hook_identity, hook_moderation,
    hook_post_success, optional_duration, record_applied_guardrail, response_object, should_run,
};

// aporia_ai.py's GUARDRAIL_NAME, the name should_proceed_based_on_metadata checks for the legacy callback
const LEGACY_GUARDRAIL_NAME: &str = "aporia";

struct AporiaVendorHook {
    guard: AporiaGuardrail,
    base: GuardrailBase,
    guardrail_name: String,
    // add_guardrail_to_applied_guardrails_header records nothing for a class built without a guardrail_name
    applied_name: Option<String>,
}

impl VendorHook for AporiaVendorHook {
    hook_identity!("AporiaGuardrail", MOD | POST);
    hook_moderation!(this, _key, data, _call_type, {
        if !should_run(&this.base, &*data, DuringCall)?
            || !proceed_based_on_metadata(&*data, &this.guardrail_name)
        {
            return Ok(());
        }
        let messages = parse_messages(data)?;
        let dynamic = dynamic_params(&this.base, &*data)?;
        let gate = ModerationGate {
            should_run: true,
            should_proceed: true,
        };
        let ran = this
            .guard
            .async_moderation_hook(gate, messages, &dynamic)
            .await
            .map_err(aporia_failure)?;
        if ran && let Some(name) = &this.applied_name {
            record_applied_guardrail(data, name);
        }
        Ok(())
    });
    hook_post_success!(this, _key, data, response, {
        if !should_run(&this.base, &*data, PostCall)? {
            return Ok(None);
        }
        let Some(text) = response_text(response) else {
            return Ok(None);
        };
        let messages = parse_messages(data)?.unwrap_or_default();
        let dynamic = dynamic_params(&this.base, &*data)?;
        let ran = this
            .guard
            .async_post_call_success_hook(true, Some(text), messages, &dynamic)
            .await
            .map_err(aporia_failure)?;
        if ran && let Some(name) = &this.applied_name {
            record_applied_guardrail(data, name);
        }
        Ok(None)
    });
}

// LiteLLM accepts a metadata.guardrails map here and finds no dynamic params in it.
fn dynamic_params(base: &GuardrailBase, data: &Object) -> Result<Object, GuardrailFailure> {
    match base.dynamic_request_body_params(data) {
        Ok(params) => Ok(params),
        Err(GuardrailSelectionError::RequestedNotList) => Ok(Object::new()),
        Err(error) => Err(GuardrailFailure::from(error)),
    }
}

// LiteLLM looks requested guardrails up in its global callback map; betterlite matches this guardrail's name.
fn proceed_based_on_metadata(data: &Object, guardrail_name: &str) -> bool {
    let Some(GuardrailValue::Object(metadata)) = data.get("metadata") else {
        return true;
    };
    let Some(GuardrailValue::Object(guardrails)) = metadata.get("guardrails") else {
        return true;
    };
    matches!(
        guardrails.get(guardrail_name),
        Some(enabled) if !matches!(enabled, GuardrailValue::Boolean(false))
    )
}

fn parse_messages(data: &Object) -> Result<Option<Vec<GuardrailMessage>>, GuardrailFailure> {
    let Some(GuardrailValue::Array(messages)) = data.get("messages") else {
        return Ok(None);
    };
    let mut parsed = Vec::new();
    for message in messages {
        let GuardrailValue::Object(fields) = message else {
            return Err(GuardrailFailure::Other(
                "messages entries must be objects".to_owned(),
            ));
        };
        let mut extra = fields.clone();
        let role = match extra.remove("role") {
            Some(GuardrailValue::Text(role)) => role,
            None | Some(_) => String::new(),
        };
        parsed.push(GuardrailMessage { role, extra });
    }
    Ok(Some(parsed))
}

// LiteLLM's convert_litellm_response_object_to_str
fn response_text(response: &GuardrailValue) -> Option<String> {
    if response_object(response) != Some("chat.completion") {
        return None;
    }
    let mut text = String::new();
    if let GuardrailValue::Object(fields) = response
        && let Some(GuardrailValue::Array(choices)) = fields.get("choices")
    {
        for choice in choices {
            if let GuardrailValue::Object(choice_fields) = choice
                && let Some(GuardrailValue::Object(message)) = choice_fields.get("message")
                && let Some(GuardrailValue::Text(content)) = message.get("content")
            {
                text.push_str(content);
            }
        }
    }
    Some(text)
}

fn aporia_failure(error: AporiaGuardrailError) -> GuardrailFailure {
    match error {
        AporiaGuardrailError::Blocked { response } => {
            let converted: GuardrailValue = match convert(&response) {
                Ok(value) => value,
                Err(failure) => return failure,
            };
            let detail = IndexMap::from([
                (
                    "error".to_owned(),
                    GuardrailValue::Text("Violated guardrail policy".to_owned()),
                ),
                ("aporia_ai_response".to_owned(), converted),
            ]);
            GuardrailFailure::HttpObject {
                status: 400_u16,
                detail,
            }
        }
        failure @ (AporiaGuardrailError::MissingEnvironment { .. }
        | AporiaGuardrailError::Timeout { .. }
        | AporiaGuardrailError::Request { .. }
        | AporiaGuardrailError::InvalidHeader { .. }
        | AporiaGuardrailError::HttpStatus { .. }
        | AporiaGuardrailError::ResponseTooLarge { .. }
        | AporiaGuardrailError::ResponseJson { .. }) => GuardrailFailure::Http {
            status: failure.status_code().as_u16(),
            detail: failure.to_string(),
        },
    }
}

pub(crate) fn build(
    ports: &ClassPorts,
    args: &AporiaArgs,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let timeout = optional_duration(args.timeout, "timeout")?.unwrap_or(DEFAULT_TIMEOUT);
    let environment = SharedEnvironment(Arc::clone(&ports.environment));
    let api_key = args
        .api_key
        .as_ref()
        .map(|key| key.expose_secret().to_owned());
    let settings = Settings::resolve(api_key, args.api_base.clone(), &environment)
        .map_err(PromptVendorError::from)?;
    let guard = AporiaGuardrail {
        settings,
        client: ports.client.client.clone(),
        timeout,
    };
    Ok(LiveGuardrail::Vendor(Box::new(AporiaVendorHook {
        guard,
        base: base.clone(),
        guardrail_name: args.name.clone(),
        applied_name: Some(args.name.clone()),
    })))
}

// the aporia_prompt_injection callback: AporiaGuardrail() with no params checks under LiteLLM's GUARDRAIL_NAME and has no guardrail_name
#[must_use]
pub fn legacy(settings: Settings, client: &ProxiedClient, base: GuardrailBase) -> LiveGuardrail {
    let guard = AporiaGuardrail {
        settings,
        client: client.client.clone(),
        timeout: DEFAULT_TIMEOUT,
    };
    LiveGuardrail::Vendor(Box::new(AporiaVendorHook {
        guard,
        base,
        guardrail_name: LEGACY_GUARDRAIL_NAME.to_owned(),
        applied_name: None,
    }))
}
