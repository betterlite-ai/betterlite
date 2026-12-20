use betterlite_http::interactions::base::Params;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_redact::secret::Redactor;
use betterlite_redact::structured::{REDACTED, SensitiveDataMasker};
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
