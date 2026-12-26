pub mod cache;
pub mod error;
pub mod flow;
mod tests;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_form::values::PartValue;
use betterlite_logging::private_json::error::PrivateJsonError;
use betterlite_logging::private_json::safe_json::{MAX_JSON_BYTES, safe_json_loads};
use betterlite_server_base::request_form::{RequestFormError, decode_request_form};
use rust_decimal::Decimal;
use secrecy::SecretString;
use serde::Deserialize;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DecodeError {
    #[error("login request exceeds its byte or nesting limit")]
    Limit,
    #[error("invalid login form")]
    Form(#[from] RequestFormError),
    #[error("invalid login JSON")]
    Json(#[source] PrivateJsonError),
    #[error("invalid login fields")]
    Fields(#[from] serde_json::Error),
}

#[derive(Debug)]
pub struct TypedValue {
    pub username: SecretString,
    pub password: SecretString,
    pub code: Option<SecretString>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Scalar {
    Text(SecretString),
    Boolean(bool),
    Number(Decimal),
}

#[derive(Default, Deserialize)]
struct Fields {
    username: Option<Scalar>,
    password: Option<Scalar>,
    code: Option<Scalar>,
}

// A NUL prefix selects the form codec; HTTP adapters add it only for the form route.
pub fn decode_login_request(bytes: &[u8]) -> Result<TypedValue, DecodeError> {
    let fields = if let Some(form) = bytes.strip_prefix(&[0]) {
        form_fields(form)?
    } else {
        let json = bytes.strip_prefix(&[1]).unwrap_or(bytes);
        let loaded = safe_json_loads(json).map_err(|error| {
            if matches!(
                error,
                PrivateJsonError::TooLarge(_, _) | PrivateJsonError::TooDeep(_)
            ) {
                DecodeError::Limit
            } else {
                DecodeError::Json(error)
            }
        })?;
        serde_json::from_value::<Fields>(loaded)?
    };
    let code = match fields.code {
        None | Some(Scalar::Boolean(false)) => None,
        Some(Scalar::Number(number)) if number.is_zero() => None,
        Some(value @ (Scalar::Text(_) | Scalar::Boolean(true) | Scalar::Number(_))) => {
            Some(credential(Some(value)))
        }
    };
    Ok(TypedValue {
        username: credential(fields.username),
        password: credential(fields.password),
        code,
    })
}

fn form_fields(bytes: &[u8]) -> Result<Fields, DecodeError> {
    let (content_type, body) = bytes.iter().position(|byte| *byte == 0).map_or(
        (b"application/x-www-form-urlencoded".as_slice(), bytes),
        |index| {
            (
                bytes.get(..index).unwrap_or_default(),
                bytes.get(index.saturating_add(1)..).unwrap_or_default(),
            )
        },
    );
    let limits = ApiLimits {
        max_json_bytes: MAX_JSON_BYTES,
        max_event_bytes: MAX_JSON_BYTES,
        max_items: 1000,
    };
    if body.len() > MAX_JSON_BYTES {
        return Err(DecodeError::Limit);
    }
    let media_type = content_type
        .split(|byte| *byte == b';')
        .next()
        .unwrap_or_default();
    if media_type != b"application/x-www-form-urlencoded" && media_type != b"multipart/form-data" {
        return Ok(Fields::default());
    }
    let parts = decode_request_form(body, content_type, &limits)?;
    let mut fields = Fields::default();
    for part in parts.items {
        let PartValue::Text(text) = part.value else {
            continue;
        };
        match part.name.as_str() {
            "username" => fields.username = Some(Scalar::Text(SecretString::from(text))),
            "password" => fields.password = Some(Scalar::Text(SecretString::from(text))),
            _ => {}
        }
    }
    Ok(fields)
}

fn credential(value: Option<Scalar>) -> SecretString {
    match value {
        Some(Scalar::Text(secret)) => secret,
        Some(Scalar::Boolean(true)) => SecretString::from("True"),
        Some(Scalar::Boolean(false)) => SecretString::from("False"),
        Some(Scalar::Number(number)) => SecretString::from(number.to_string()),
        None => SecretString::from("None"),
    }
}
