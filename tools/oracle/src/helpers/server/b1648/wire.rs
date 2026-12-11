use std::collections::BTreeMap;
use std::sync::PoisonError;

use betterlite_config::sections::settings::JsonValue;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::HelperResult;
use betterlite_secret_managers::secret_read_dispatch::http_transport::{
    HttpMethod, HttpRequest, RequestHeader, TlsVerification,
};
use betterlite_server_management::config_override_support::models::OverrideKind;
use betterlite_server_management::env_value_codec::decrypt_env;
use betterlite_server_ops::cyberark_config_routes::testing::Fixture;
use serde_json::json;

use super::failure;

// Mirrors tools/oracle/helpers/b1648/fixtures/world.py's Answer.
pub(super) fn answer(fixture: &Fixture, responses: Vec<JsonValue>) -> HelperResult {
    Ok(json!({
        "responses": responses,
        "environment": environment(fixture),
        "stored": stored(fixture)?,
        "upstream": upstream(fixture),
    }))
}

fn environment(fixture: &Fixture) -> BTreeMap<&'static str, Option<String>> {
    let values = fixture.values();
    OverrideKind::CyberArk
        .fields()
        .iter()
        .map(|field| (field.name, values.get(field.env_var).cloned()))
        .collect()
}

fn stored(fixture: &Fixture) -> Result<JsonValue, Box<HelperError>> {
    let row = fixture
        .store
        .row
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let Some(value) = row else {
        return Ok(JsonValue::Null);
    };
    let parsed = match value {
        JsonValue::String(text) => {
            serde_json::from_str(&text).map_err(|error| failure(error.to_string()))?
        }
        other @ (JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::Array(_)
        | JsonValue::Object(_)) => other,
    };
    match parsed {
        JsonValue::Object(entries) => Ok(JsonValue::Object(decrypt_env(
            &entries,
            &fixture.state.cipher,
        ))),
        JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::String(_)
        | JsonValue::Array(_) => Ok(JsonValue::Null),
    }
}

fn upstream(fixture: &Fixture) -> Vec<JsonValue> {
    fixture
        .exchange
        .calls
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .map(upstream_request)
        .collect()
}

fn upstream_request(request: &HttpRequest) -> JsonValue {
    json!({
        "method": method_name(request.method),
        "url": request.url.clone(),
        "authorization": authorization(&request.headers),
        "verify_tls": verify_tls(&request.tls),
        "certificate": certificate(request).unwrap_or(JsonValue::Null),
    })
}

const fn method_name(method: HttpMethod) -> &'static str {
    match method {
        HttpMethod::Get => "GET",
        HttpMethod::Post => "POST",
        HttpMethod::Delete => "DELETE",
    }
}

fn authorization(headers: &[(&'static str, RequestHeader)]) -> Option<String> {
    headers
        .iter()
        .find(|header| header.0.eq_ignore_ascii_case("authorization"))
        .map(|header| header.1.expose().to_owned())
}

const fn verify_tls(tls: &TlsVerification) -> bool {
    match tls {
        TlsVerification::Enabled => true,
        TlsVerification::Disabled => false,
        TlsVerification::CaFile(_) => true,
    }
}

fn certificate(request: &HttpRequest) -> Option<JsonValue> {
    let certificate = request.certificate.as_ref()?;
    Some(json!({
        "certificate": certificate.certificate_path.clone(),
        "key": certificate.key_path.clone(),
    }))
}
