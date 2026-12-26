use super::error::SsoDebugError;
use crate::jwt_display::{SsoDebugClaims, render as render_template};
use betterlite_auth::sso_types::identity::OAUTH_TOKEN_FIELDS;
use betterlite_logging::analytics::python::repr;
use betterlite_models::controls::json_value::JsonValue;
use std::collections::BTreeMap;

pub type Claims = SsoDebugClaims<BTreeMap<String, JsonValue>, BTreeMap<String, JsonValue>>;

pub fn render(mut claims: Claims) -> Result<String, SsoDebugError> {
    claims
        .parsed_by_proxy
        .retain(|name, value| !name.starts_with('_') && !matches!(value, JsonValue::Null));
    scrub(&mut claims.parsed_by_proxy);
    scrub(&mut claims.raw_claims);
    scrub(&mut claims.access_token_claims);
    for value in claims.parsed_by_proxy.values_mut() {
        if matches!(value, JsonValue::Array(_) | JsonValue::Object(_)) {
            *value = JsonValue::Text(repr(value)?);
        }
    }
    Ok(render_template(&claims)?)
}

// Scrub nested userinfo too: stringifying a compound parsed field must not bring bearer values back.
fn scrub(fields: &mut BTreeMap<String, JsonValue>) {
    fields.retain(|name, _| !OAUTH_TOKEN_FIELDS.contains(&name.as_str()));
    for value in fields.values_mut() {
        scrub_value(value);
    }
}

fn scrub_value(value: &mut JsonValue) {
    match value {
        JsonValue::Object(fields) => {
            fields.retain(|name, _| !OAUTH_TOKEN_FIELDS.contains(&name.as_str()));
            for nested in fields.values_mut() {
                scrub_value(nested);
            }
        }
        JsonValue::Array(items) => {
            for item in items {
                scrub_value(item);
            }
        }
        JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Text(_) => {}
    }
}
