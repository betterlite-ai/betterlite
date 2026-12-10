use betterlite_config::sections::settings::JsonValue;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};

// the source writes exception text verbatim; credential values from callback_vars are masked
pub(super) fn redacted_details(details: &str, logging: &JsonValue) -> String {
    let mut redacted = details.to_owned();
    for secret in callback_var_values(logging) {
        redacted = redacted.replace(secret.as_str(), "REDACTED");
    }
    match Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH) {
        Ok(redactor) => redactor.redact_string(redacted.as_str()),
        Err(_error) => redacted,
    }
}

fn callback_var_values(logging: &JsonValue) -> Vec<String> {
    let JsonValue::Array(entries) = logging else {
        return Vec::new();
    };
    let mut values = Vec::new();
    for entry in entries {
        let JsonValue::Object(fields) = entry else {
            continue;
        };
        let Some(callback_vars) = fields.get("callback_vars").and_then(JsonValue::as_object) else {
            continue;
        };
        for value in callback_vars.values() {
            if let JsonValue::String(text) = value
                && !text.is_empty()
            {
                values.push(text.clone());
            }
        }
    }
    values
}
