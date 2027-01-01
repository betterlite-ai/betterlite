use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use betterlite_error::envelope::WireField;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_error::openai::{OpenaiSdkBody, sdk_body};
use betterlite_error::rate_limit::{RateLimitCategory, RateLimitDimension};
use betterlite_models::call_helpers::headers::{
    AdditionalHeaders, HeaderSource, process_response_headers,
};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use betterlite_router::router_core::no_deployment::NoDeploymentType;
use betterlite_sdk::router_completion::types::RouterError;
use serde::Serialize;

// jsonable_encoder's vars() of the exception: LiteLLM's and openai's APIError attributes, without httpx's response and request objects
#[derive(Serialize)]
struct FailedItem<'error> {
    status_code: u16,
    message: String,
    model: Option<String>,
    llm_provider: Option<String>,
    litellm_debug_info: Option<String>,
    max_retries: Option<u32>,
    num_retries: Option<u32>,
    body: Option<ItemBody<'error>>,
    code: Option<String>,
    // openai.APIError, APIConnectionError and APIResponseValidationError have no request_id, and the rest are no openai errors
    #[serde(flatten)]
    class: Option<ClassFields<'error>>,
    // the router stamps the deployment it picked on the exception it raises
    #[serde(skip_serializing_if = "Option::is_none")]
    failed_deployment_id: Option<&'error str>,
    // exception_type stamps the provider's answer headers on what it raises
    #[serde(skip_serializing_if = "Option::is_none")]
    litellm_response_headers: Option<AdditionalHeaders>,
    // the async wrapper stamps the call's timeout on the exception
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout: Option<&'error Json>,
}

// Some classes keep only type, param and code of the provider's body.
#[derive(Serialize)]
#[serde(untagged)]
enum ItemBody<'error> {
    Sent(&'error Json),
    Kept(OpenaiSdkBody),
}

// what each exception class sets past the common attributes
#[derive(Serialize)]
#[serde(untagged)]
enum ClassFields<'error> {
    // headers is the headers= the error was raised with, never the provider's answer headers
    RateLimit {
        request_id: Option<String>,
        category: &'error RateLimitCategory,
        rate_limit_type: Option<&'error RateLimitDimension>,
        headers: Option<&'error BTreeMap<String, String>>,
        detail: String,
    },
    // litellm.Timeout keeps the headers= it was handed and, as an openai.APITimeoutError, no request_id
    Timeout {
        headers: Option<String>,
    },
    // openai.APIStatusError reads x-request-id off its response
    Status {
        request_id: Option<String>,
    },
}

// RouterRateLimitError is a ValueError, so vars() holds only what its __init__ sets
#[derive(Serialize)]
struct CooledItem<'error> {
    cooldown_time: f64,
    all_deployments_in_cooldown: bool,
    #[serde(rename = "type")]
    kind: &'error str,
}

pub(super) fn failed_item(
    error: &RouterError,
    redactor: &Redactor,
) -> Result<JsonMap, serde_json::Error> {
    if let Some(facts) = &error.no_deployment {
        let item = CooledItem {
            cooldown_time: facts.cooldown_time,
            all_deployments_in_cooldown: facts.error_type
                == NoDeploymentType::AllInCooldown.wire_name(),
            kind: &facts.error_type,
        };
        return serde_json::from_value(serde_json::to_value(item)?);
    }
    let class = &error.class;
    let metadata = class.metadata();
    let message = class_message(class);
    let item = FailedItem {
        status_code: metadata.status_code,
        message: message.clone(),
        model: metadata.model,
        llm_provider: metadata.provider,
        litellm_debug_info: None,
        max_retries: metadata.retry.max_retries,
        num_retries: metadata.retry.num_retries,
        body: error.sent_body.as_deref().map(ItemBody::Sent).or_else(|| {
            sdk_body(class)
                .filter(|body| body.kind.is_some() || body.param.is_some() || body.code.is_some())
                .map(ItemBody::Kept)
        }),
        code: metadata.openai_code,
        class: class_fields(class, message),
        failed_deployment_id: error.failed_deployment_id.as_deref(),
        litellm_response_headers: error
            .response_headers
            .as_ref()
            .map(|headers| process_response_headers(HeaderSource::Upstream(&headers.0))),
        timeout: error.timeout.as_deref(),
    };
    item_fields(item, metadata.param, metadata.error_type, redactor)
}

fn item_fields(
    item: FailedItem<'_>,
    param: WireField,
    error_type: WireField,
    redactor: &Redactor,
) -> Result<JsonMap, serde_json::Error> {
    let mut fields: JsonMap = serde_json::from_value(serde_json::to_value(item)?)?;
    for (name, field) in [("param", param), ("type", error_type)] {
        let value = match field {
            WireField::Text(text) => JsonValue::String(text),
            WireField::Null => JsonValue::Null,
            // an attribute the exception never set is no key of vars()
            WireField::Missing(_) => continue,
        };
        fields.insert(name.to_owned(), value);
    }
    // a provider can echo the deployment's key in its error, so the caller never sees these raw
    for name in ["body", "param", "type", "code"] {
        if let Some(value) = fields.get_mut(name) {
            redact_value(value, redactor);
        }
    }
    Ok(fields)
}

fn redact_value(value: &mut JsonValue, redactor: &Redactor) {
    match value {
        JsonValue::String(text) => *text = redactor.redact_string(text),
        JsonValue::Array(items) => {
            for item in items {
                redact_value(item, redactor);
            }
        }
        JsonValue::Object(fields) => {
            for field in fields.values_mut() {
                redact_value(field, redactor);
            }
        }
        JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) => {}
    }
}

fn class_fields(class: &ErrorClass, message: String) -> Option<ClassFields<'_>> {
    match class {
        ErrorClass::RateLimit(details) => Some(ClassFields::RateLimit {
            request_id: None,
            category: &details.category,
            rate_limit_type: details.dimension.as_ref(),
            headers: Some(&details.headers).filter(|headers| !headers.is_empty()),
            detail: message,
        }),
        ErrorClass::Timeout(_) => Some(ClassFields::Timeout { headers: None }),
        ErrorClass::Authentication(_)
        | ErrorClass::NotFound(_)
        | ErrorClass::PermissionDenied(_)
        | ErrorClass::BadRequest(_)
        | ErrorClass::UnprocessableEntity(_)
        | ErrorClass::ContextWindowExceeded(_)
        | ErrorClass::ContentPolicyViolation(_)
        | ErrorClass::ServiceUnavailable(_)
        | ErrorClass::BadGateway(_)
        | ErrorClass::InternalServer(_)
        | ErrorClass::UnsupportedParams(_)
        | ErrorClass::MidStreamFallback(_) => Some(ClassFields::Status { request_id: None }),
        ErrorClass::Api(_)
        | ErrorClass::ApiConnection(_)
        | ErrorClass::ApiResponseValidation(_)
        | ErrorClass::JsonSchemaValidation(_)
        | ErrorClass::BudgetExceeded(_)
        | ErrorClass::GuardrailRaised(_)
        | ErrorClass::Unclassified(_) => None,
    }
}
