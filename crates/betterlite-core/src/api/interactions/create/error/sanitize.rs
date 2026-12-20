use betterlite_error::error::ErrorClass;
use betterlite_http::interactions::base::Params;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_redact::secret::Redactor;
use betterlite_redact::structured::{REDACTED, SensitiveDataMasker};
use secrecy::{ExposeSecret, SecretString};
// a configured key often has no known prefix, so the pattern redactor misses it when a provider echoes it back
pub(super) fn without_credential(text: &str, credential: Option<&SecretString>) -> String {
    match credential.map(ExposeSecret::expose_secret) {
        Some(secret) if !secret.is_empty() => text.replace(secret, REDACTED),
        Some(_) | None => text.to_owned(),
    }
}
pub(super) fn scrub_class(class: &mut ErrorClass, credential: Option<&SecretString>) {
    let text = match class {
        ErrorClass::Authentication(details) => &mut details.message,
        ErrorClass::NotFound(details) => &mut details.message,
        ErrorClass::PermissionDenied(details) => &mut details.message,
        ErrorClass::BadRequest(details)
        | ErrorClass::ContextWindowExceeded(details)
        | ErrorClass::ContentPolicyViolation(details) => &mut details.message,
        ErrorClass::UnprocessableEntity(details) => &mut details.message,
        ErrorClass::Timeout(details) => &mut details.context.message,
        ErrorClass::RateLimit(details) => &mut details.context.message,
        ErrorClass::Api(details) => &mut details.context.message,
        ErrorClass::MidStreamFallback(details) => &mut details.context.message,
        ErrorClass::ServiceUnavailable(details)
        | ErrorClass::BadGateway(details)
        | ErrorClass::InternalServer(details)
        | ErrorClass::ApiConnection(details)
        | ErrorClass::ApiResponseValidation(details)
        | ErrorClass::UnsupportedParams(details)
        | ErrorClass::Unclassified(details) => &mut details.message,
        ErrorClass::GuardrailRaised(details) => &mut details.message,
        ErrorClass::JsonSchemaValidation(details) => &mut details.raw_response,
        ErrorClass::BudgetExceeded(details) => match details.message.as_mut() {
            Some(message) => message,
            None => return,
        },
    };
    *text = without_credential(text, credential);
}
pub(crate) fn params(params: &Params, redactor: &Redactor) -> Params {
    let masker = SensitiveDataMasker::default();
    params
        .iter()
        .map(|(name, value)| {
            (
                name.clone(),
                redact_value(&masker, name, value, Some(redactor)),
            )
        })
        .collect()
}
pub(crate) fn masked(params: &Params) -> Params {
    let masker = SensitiveDataMasker::default();
    params
        .iter()
        .map(|(name, value)| (name.clone(), redact_value(&masker, name, value, None)))
        .collect()
}
fn redact_value(
    masker: &SensitiveDataMasker,
    name: &str,
    value: &JsonValue,
    redactor: Option<&Redactor>,
) -> JsonValue {
    if masker.is_sensitive_key(name, &[]) {
        return JsonValue::Text(REDACTED.to_owned());
    }
    match value {
        JsonValue::Text(text) => JsonValue::Text(match redactor {
            Some(redactor) => redactor.redact_string(text),
            None => text.clone(),
        }),
        JsonValue::Array(items) => JsonValue::Array(
            items
                .iter()
                .map(|item| redact_value(masker, "", item, redactor))
                .collect(),
        ),
        JsonValue::Object(fields) => JsonValue::Object(
            fields
                .iter()
                .map(|(key, item)| (key.clone(), redact_value(masker, key, item, redactor)))
                .collect(),
        ),
        JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) => value.clone(),
    }
}
