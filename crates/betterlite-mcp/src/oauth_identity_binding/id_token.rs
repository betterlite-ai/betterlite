use std::fmt::Write as _;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use betterlite_db::mcp_stored_contracts::JsonValue;
use chrono::{DateTime, Utc};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode};

use super::{JsonFields, MCPOAuthIdentityBinding, Rejection};

mod claims;
mod tests;

// LiteLLM's _select_signing_key and _decode_id_token, with PyJWT's header and claim rules applied by hand.
pub fn verify_id_token(
    id_token: &str,
    keys: &[JsonValue],
    binding: &MCPOAuthIdentityBinding,
    now: DateTime<Utc>,
) -> Result<JsonFields, Rejection> {
    let header = decode_header(id_token)?;
    let key = select_signing_key(&header, keys)?;
    let decoding_key = decoding_key(key)?;
    let algorithm = allowed_algorithm(&header)?;
    let claims = verify_signature(id_token, &decoding_key, algorithm)?;
    claims::verify_claims(&claims, binding, now.timestamp())?;
    Ok(claims)
}

fn decode_header(id_token: &str) -> Result<JsonFields, Rejection> {
    let segment = header_segment(id_token);
    let bytes = URL_SAFE_NO_PAD
        .decode(segment.trim_end_matches('='))
        .map_err(|_error| {
            Rejection::binding_failed("invalid id_token header or issuer signing key".to_owned())
        })?;
    let header: JsonFields = serde_json::from_slice(&bytes).map_err(|_error| {
        Rejection::binding_failed("invalid id_token header or issuer signing key".to_owned())
    })?;
    validate_header(&header)?;
    Ok(header)
}

fn header_segment(id_token: &str) -> &str {
    match id_token.split_once('.') {
        Some((header, _rest)) => header,
        None => id_token,
    }
}

// PyJWT's get_unverified_header: a kid or crit parameter it cannot accept fails the header itself.
fn validate_header(header: &JsonFields) -> Result<(), Rejection> {
    if let Some(kid) = header.get("kid")
        && !matches!(kid, JsonValue::String(_))
    {
        return Err(Rejection::binding_failed(
            "invalid id_token header or issuer signing key".to_owned(),
        ));
    }
    let Some(crit) = header.get("crit") else {
        return Ok(());
    };
    let JsonValue::Array(extensions) = crit else {
        return Err(Rejection::binding_failed(
            "invalid id_token header or issuer signing key".to_owned(),
        ));
    };
    if extensions.is_empty() {
        return Err(Rejection::binding_failed(
            "invalid id_token header or issuer signing key".to_owned(),
        ));
    }
    for extension in extensions {
        let JsonValue::String(name) = extension else {
            return Err(Rejection::binding_failed(
                "invalid id_token header or issuer signing key".to_owned(),
            ));
        };
        if name != "b64" || !header.contains_key(name.as_str()) {
            return Err(Rejection::binding_failed(
                "invalid id_token header or issuer signing key".to_owned(),
            ));
        }
    }
    Ok(())
}

fn select_signing_key<'keys>(
    header: &JsonFields,
    keys: &'keys [JsonValue],
) -> Result<&'keys JsonValue, Rejection> {
    let kid = header.get("kid");
    for key in keys {
        if kid.is_none() || key_kid(key) == kid {
            return Ok(key);
        }
    }
    Err(not_found(kid))
}

fn key_kid(key: &JsonValue) -> Option<&JsonValue> {
    match key {
        JsonValue::Object(fields) => fields.get("kid"),
        JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::String(_)
        | JsonValue::Array(_) => None,
    }
}

fn not_found(kid: Option<&JsonValue>) -> Rejection {
    Rejection::binding_failed(format!(
        "id_token signing key (kid={}) not found in the issuer's JWKS",
        kid_repr(kid)
    ))
}

fn kid_repr(kid: Option<&JsonValue>) -> String {
    match kid {
        Some(JsonValue::String(text)) => quote_repr(text),
        Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::Array(_)
            | JsonValue::Object(_),
        )
        | None => "None".to_owned(),
    }
}

fn quote_repr(text: &str) -> String {
    let mut repr = String::from("'");
    for character in text.chars() {
        match character {
            '\'' => repr.push_str("\\'"),
            '\\' => repr.push_str("\\\\"),
            '\n' => repr.push_str("\\n"),
            '\r' => repr.push_str("\\r"),
            '\t' => repr.push_str("\\t"),
            '\u{7f}' => repr.push_str("\\x7f"),
            ' '..='~' => repr.push(character),
            control if u32::from(control) < 0x20 => {
                write!(repr, "\\x{:02x}", u32::from(control)).unwrap_or(());
            }
            other => repr.push(other),
        }
    }
    repr.push('\'');
    repr
}

fn text_field<'fields>(fields: &'fields JsonFields, name: &str) -> Result<&'fields str, Rejection> {
    match fields.get(name) {
        Some(JsonValue::String(text)) => Ok(text),
        None
        | Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::Array(_)
            | JsonValue::Object(_),
        ) => Err(Rejection::binding_failed(
            "invalid id_token header or issuer signing key".to_owned(),
        )),
    }
}

fn decoding_key(key: &JsonValue) -> Result<DecodingKey, Rejection> {
    let JsonValue::Object(fields) = key else {
        return Err(Rejection::binding_failed(
            "invalid id_token header or issuer signing key".to_owned(),
        ));
    };
    match text_field(fields, "kty")? {
        "RSA" => {
            DecodingKey::from_rsa_components(text_field(fields, "n")?, text_field(fields, "e")?)
                .map_err(|_error| {
                    Rejection::binding_failed(
                        "invalid id_token header or issuer signing key".to_owned(),
                    )
                })
        }
        "EC" => DecodingKey::from_ec_components(text_field(fields, "x")?, text_field(fields, "y")?)
            .map_err(|_error| {
                Rejection::binding_failed(
                    "invalid id_token header or issuer signing key".to_owned(),
                )
            }),
        "OKP" => DecodingKey::from_ed_components(text_field(fields, "x")?).map_err(|_error| {
            Rejection::binding_failed("invalid id_token header or issuer signing key".to_owned())
        }),
        "oct" => DecodingKey::from_base64_secret(text_field(fields, "k")?).map_err(|_error| {
            Rejection::binding_failed("invalid id_token header or issuer signing key".to_owned())
        }),
        _ => Err(Rejection::binding_failed(
            "invalid id_token header or issuer signing key".to_owned(),
        )),
    }
}

fn allowed_algorithm(header: &JsonFields) -> Result<Algorithm, Rejection> {
    let Some(alg) = header.get("alg") else {
        return Err(Rejection::binding_failed(
            "id_token validation failed: Algorithm not specified".to_owned(),
        ));
    };
    let JsonValue::String(name) = alg else {
        return Err(Rejection::binding_failed(
            "id_token validation failed: The specified alg value is not allowed".to_owned(),
        ));
    };
    algorithm_by_name(name).ok_or_else(|| {
        Rejection::binding_failed(
            "id_token validation failed: The specified alg value is not allowed".to_owned(),
        )
    })
}

fn algorithm_by_name(name: &str) -> Option<Algorithm> {
    match name {
        "RS256" => Some(Algorithm::RS256),
        "RS384" => Some(Algorithm::RS384),
        "RS512" => Some(Algorithm::RS512),
        "PS256" => Some(Algorithm::PS256),
        "PS384" => Some(Algorithm::PS384),
        "PS512" => Some(Algorithm::PS512),
        "ES256" => Some(Algorithm::ES256),
        "ES384" => Some(Algorithm::ES384),
        _ => None,
    }
}

fn verify_signature(
    id_token: &str,
    key: &DecodingKey,
    algorithm: Algorithm,
) -> Result<JsonFields, Rejection> {
    let mut validation = Validation::new(algorithm);
    validation.required_spec_claims.clear();
    validation.validate_exp = false;
    validation.validate_nbf = false;
    validation.validate_aud = false;
    validation.leeway = 0;
    decode::<JsonFields>(id_token, key, &validation)
        .map(|token| token.claims)
        .map_err(|error| Rejection::binding_failed(format!("id_token validation failed: {error}")))
}
