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
// the message and the body type, param and code all carry provider text, so each one can echo the key
fn provider_texts<'text>(
    message: &'text mut String,
    body: [&'text mut Option<String>; 3],
) -> Vec<&'text mut String> {
    let mut texts = vec![message];
    texts.extend(body.into_iter().filter_map(Option::as_mut));
    texts
}
pub(super) fn scrub_class(class: &mut ErrorClass, credential: Option<&SecretString>) {
    let texts = match class {
        ErrorClass::Authentication(details) => provider_texts(
            &mut details.message,
            [
                &mut details.body_type,
                &mut details.body_param,
                &mut details.body_code,
            ],
        ),
        ErrorClass::NotFound(details) => provider_texts(
            &mut details.message,
            [
                &mut details.body_type,
                &mut details.body_param,
                &mut details.body_code,
            ],
        ),
        ErrorClass::PermissionDenied(details) => provider_texts(
            &mut details.message,
            [
                &mut details.body_type,
                &mut details.body_param,
                &mut details.body_code,
            ],
        ),
        ErrorClass::BadRequest(details)
        | ErrorClass::ContextWindowExceeded(details)
        | ErrorClass::ContentPolicyViolation(details) => provider_texts(
            &mut details.message,
            [
                &mut details.body_type,
                &mut details.body_param,
                &mut details.body_code,
            ],
        ),
        ErrorClass::UnprocessableEntity(details) => provider_texts(
            &mut details.message,
            [
                &mut details.body_type,
                &mut details.body_param,
                &mut details.body_code,
            ],
        ),
        ErrorClass::Timeout(details) => {
            let context = &mut details.context;
            provider_texts(
                &mut context.message,
                [
                    &mut context.body_type,
                    &mut context.body_param,
                    &mut context.body_code,
                ],
            )
        }
        ErrorClass::RateLimit(details) => {
            let context = &mut details.context;
            provider_texts(
                &mut context.message,
                [
                    &mut context.body_type,
                    &mut context.body_param,
                    &mut context.body_code,
                ],
            )
        }
        ErrorClass::Api(details) => {
            let context = &mut details.context;
            provider_texts(
                &mut context.message,
                [
                    &mut context.body_type,
                    &mut context.body_param,
                    &mut context.body_code,
                ],
            )
        }
        ErrorClass::MidStreamFallback(details) => {
            let context = &mut details.context;
            let mut texts = provider_texts(
                &mut context.message,
                [
                    &mut context.body_type,
                    &mut context.body_param,
                    &mut context.body_code,
                ],
            );
            texts.push(&mut details.generated_content);
            texts
        }
        ErrorClass::ServiceUnavailable(details)
        | ErrorClass::BadGateway(details)
        | ErrorClass::InternalServer(details)
        | ErrorClass::ApiConnection(details)
        | ErrorClass::ApiResponseValidation(details)
        | ErrorClass::UnsupportedParams(details)
        | ErrorClass::Unclassified(details) => provider_texts(
            &mut details.message,
            [
                &mut details.body_type,
                &mut details.body_param,
                &mut details.body_code,
            ],
        ),
        ErrorClass::GuardrailRaised(details) => vec![&mut details.message],
        ErrorClass::JsonSchemaValidation(details) => vec![&mut details.raw_response],
        ErrorClass::BudgetExceeded(details) => details.message.iter_mut().collect(),
    };
    for text in texts {
        *text = without_credential(text, credential);
    }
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
