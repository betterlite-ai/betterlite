use betterlite_config::sections::settings::JsonValue;
use betterlite_error::envelope::WireField;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_error::openai::sdk_body;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::router_call_contract::error::GenericError;

// an exception attribute's name and its value, in the order vars() lists them
type Fields = Vec<(&'static str, JsonValue)>;

// jsonable_encoder's vars() of the exception: LiteLLM's and openai's APIError attributes, without httpx's response and request objects
pub(super) fn failed_item(error: &GenericError) -> Result<JsonMap, serde_json::Error> {
    let class = error.class();
    let message = class_message(&class);
    let mut fields = common_fields(&class, message.clone())?;
    fields.extend(class_fields(&class, message)?);
    let mut item: JsonMap = fields
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect();
    let GenericError::Failed(failure) = error else {
        return Ok(item);
    };
    // the router stamps the deployment it picked on the exception it raises
    if let Some(deployment) = &failure.failed_deployment_id {
        item.insert(
            "failed_deployment_id".to_owned(),
            JsonValue::String(deployment.clone()),
        );
    }
    // exception_type stamps the provider's answer headers on what it raises
    if let Some(headers) = &failure.response_headers {
        let answered = headers
            .0
            .iter()
            .map(|(name, value)| (name.clone(), JsonValue::String(value.clone())))
            .collect();
        item.insert(
            "litellm_response_headers".to_owned(),
            JsonValue::Object(answered),
        );
    }
    Ok(item)
}

// the attributes every LiteLLM exception and openai.APIError set
fn common_fields(class: &ErrorClass, message: String) -> Result<Fields, serde_json::Error> {
    let metadata = class.metadata();
    let retry = metadata.retry;
    let mut fields = vec![
        ("status_code", JsonValue::from(metadata.status_code)),
        ("message", JsonValue::String(message)),
        ("model", serde_json::to_value(metadata.model)?),
        ("llm_provider", serde_json::to_value(metadata.provider)?),
        ("litellm_debug_info", JsonValue::Null),
        ("max_retries", serde_json::to_value(retry.max_retries)?),
        ("num_retries", serde_json::to_value(retry.num_retries)?),
        ("body", provider_body(class)?),
        ("code", serde_json::to_value(metadata.openai_code)?),
    ];
    for (name, field) in [("param", metadata.param), ("type", metadata.error_type)] {
        match field {
            WireField::Text(text) => fields.push((name, JsonValue::String(text))),
            WireField::Null => fields.push((name, JsonValue::Null)),
            // an attribute the exception never set is no key of vars()
            WireField::Missing(_) => {}
        }
    }
    Ok(fields)
}

// openai.APIError's body: the provider's error object, whose type, param and code the class keeps
fn provider_body(class: &ErrorClass) -> Result<JsonValue, serde_json::Error> {
    let kept = sdk_body(class)
        .filter(|body| body.kind.is_some() || body.param.is_some() || body.code.is_some());
    serde_json::to_value(kept)
}

// what each exception class sets past the common attributes
fn class_fields(class: &ErrorClass, message: String) -> Result<Fields, serde_json::Error> {
    let fields = match class {
        ErrorClass::RateLimit(details) => {
            // the headers= the error was raised with, never the provider's answer headers
            let explicit = Some(&details.headers).filter(|headers| !headers.is_empty());
            vec![
                ("request_id", JsonValue::Null),
                ("category", serde_json::to_value(details.category)?),
                ("rate_limit_type", serde_json::to_value(details.dimension)?),
                ("headers", serde_json::to_value(explicit)?),
                ("detail", JsonValue::String(message)),
            ]
        }
        // litellm.Timeout keeps the headers= it was handed and, as an openai.APITimeoutError, no request_id
        ErrorClass::Timeout(_) => vec![("headers", JsonValue::Null)],
        // openai.APIStatusError reads x-request-id off its response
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
        | ErrorClass::MidStreamFallback(_) => vec![("request_id", JsonValue::Null)],
        // openai.APIError, APIConnectionError and APIResponseValidationError have no request_id, and the rest are no openai errors
        ErrorClass::Api(_)
        | ErrorClass::ApiConnection(_)
        | ErrorClass::ApiResponseValidation(_)
        | ErrorClass::JsonSchemaValidation(_)
        | ErrorClass::BudgetExceeded(_)
        | ErrorClass::GuardrailRaised(_)
        | ErrorClass::Unclassified(_) => Vec::new(),
    };
    Ok(fields)
}
