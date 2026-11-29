use std::cmp::Ordering;

use betterlite_db::mcp_stored_contracts::JsonValue;
use serde_json::Number;

use super::validation_failed;
use crate::oauth_identity_binding::{JsonFields, MCPOAuthIdentityBinding, Rejection};

const REQUIRED_CLAIMS: [&str; 5] = ["iss", "exp", "aud", "sub", "iat"];

// PyJWT's claim order and messages, after the signature: required claims, iat, nbf, exp, iss, aud, sub, jti.
pub(super) fn verify_claims(
    claims: &JsonFields,
    binding: &MCPOAuthIdentityBinding,
    now: i64,
) -> Result<(), Rejection> {
    require_claims(claims)?;
    check_issued_at(claims, now)?;
    check_not_before(claims, now)?;
    check_expiry(claims, now)?;
    check_issuer(claims, binding)?;
    check_audience(claims, binding)?;
    check_subject(claims)?;
    check_jwt_id(claims)?;
    Ok(())
}

// PyJWT's _validate_required_claims: a claim that is absent or null is missing.
fn require_claims(claims: &JsonFields) -> Result<(), Rejection> {
    for claim in REQUIRED_CLAIMS {
        let present = claims
            .get(claim)
            .is_some_and(|value| !matches!(value, JsonValue::Null));
        if !present {
            return Err(missing_claim(claim));
        }
    }
    Ok(())
}

fn missing_claim(claim: &str) -> Rejection {
    validation_failed(&format!("Token is missing the \"{claim}\" claim"))
}

// PyJWT's _validate_iat: the issued-at second may not be later than now.
fn check_issued_at(claims: &JsonFields, now: i64) -> Result<(), Rejection> {
    let order = claim_time_order(
        claims,
        "iat",
        "Issued At claim (iat) must be an integer.",
        now,
    )?;
    if order == Ordering::Greater {
        return Err(validation_failed("The token is not yet valid (iat)"));
    }
    Ok(())
}

// PyJWT's _validate_nbf: only a present not-before claim is checked.
fn check_not_before(claims: &JsonFields, now: i64) -> Result<(), Rejection> {
    if !claims.contains_key("nbf") {
        return Ok(());
    }
    let order = claim_time_order(
        claims,
        "nbf",
        "Not Before claim (nbf) must be an integer.",
        now,
    )?;
    if order == Ordering::Greater {
        return Err(validation_failed("The token is not yet valid (nbf)"));
    }
    Ok(())
}

// PyJWT's _validate_exp: an expiry equal to the current second is already expired.
fn check_expiry(claims: &JsonFields, now: i64) -> Result<(), Rejection> {
    let order = claim_time_order(
        claims,
        "exp",
        "Expiration Time claim (exp) must be an integer.",
        now,
    )?;
    if order != Ordering::Greater {
        return Err(validation_failed("Signature has expired"));
    }
    Ok(())
}

// PyJWT's int(payload[name]) compared with now; a float is cut toward zero first.
fn claim_time_order(
    claims: &JsonFields,
    name: &str,
    message: &str,
    now: i64,
) -> Result<Ordering, Rejection> {
    let Some(JsonValue::Number(number)) = claims.get(name) else {
        return Err(validation_failed(message));
    };
    seconds_order(number, now).ok_or_else(|| validation_failed(message))
}

fn seconds_order(number: &Number, now: i64) -> Option<Ordering> {
    if let Some(value) = number.as_i64() {
        return Some(value.cmp(&now));
    }
    if let Some(value) = number.as_u64() {
        return Some(match i64::try_from(value) {
            Ok(value) => value.cmp(&now),
            Err(_error) => Ordering::Greater,
        });
    }
    let value = number.as_f64()?;
    if !value.is_finite() {
        return None;
    }
    let truncated = value.trunc();
    match truncated.to_string().parse::<i64>() {
        Ok(seconds) => Some(seconds.cmp(&now)),
        Err(_error) if truncated.is_sign_negative() => Some(Ordering::Less),
        Err(_error) => Some(Ordering::Greater),
    }
}

// PyJWT's _validate_iss: a string equal to the binding issuer.
fn check_issuer(claims: &JsonFields, binding: &MCPOAuthIdentityBinding) -> Result<(), Rejection> {
    let Some(issuer) = claims.get("iss") else {
        return Err(missing_claim("iss"));
    };
    let JsonValue::String(issuer_text) = issuer else {
        return Err(validation_failed("Payload Issuer (iss) must be a string"));
    };
    if issuer_text.as_str() != binding.issuer.as_str() {
        return Err(validation_failed("Invalid issuer"));
    }
    Ok(())
}

// PyJWT's _validate_aud: a truthy aud that is a string or a list of strings, one of them in the binding's list.
fn check_audience(claims: &JsonFields, binding: &MCPOAuthIdentityBinding) -> Result<(), Rejection> {
    let Some(audience) = claims.get("aud") else {
        return Err(missing_claim("aud"));
    };
    if falsy(audience) {
        return Err(missing_claim("aud"));
    }
    let token_audiences: Vec<&str> = match audience {
        JsonValue::String(name) => vec![name.as_str()],
        JsonValue::Array(names) => {
            let mut collected = Vec::with_capacity(names.len());
            for name in names {
                let JsonValue::String(text) = name else {
                    return Err(validation_failed("Invalid claim format in token"));
                };
                collected.push(text.as_str());
            }
            collected
        }
        JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Object(_) => {
            return Err(validation_failed("Invalid claim format in token"));
        }
    };
    let matched = binding
        .audiences
        .iter()
        .any(|expected| token_audiences.contains(&expected.as_str()));
    if !matched {
        return Err(validation_failed("Audience doesn't match"));
    }
    Ok(())
}

// Python truthiness, which PyJWT applies to aud before it looks at the shape.
fn falsy(value: &JsonValue) -> bool {
    match value {
        JsonValue::Null => true,
        JsonValue::Bool(flag) => !flag,
        JsonValue::Number(number) => number.as_f64().is_none_or(|value| value == 0.0),
        JsonValue::String(text) => text.is_empty(),
        JsonValue::Array(items) => items.is_empty(),
        JsonValue::Object(fields) => fields.is_empty(),
    }
}

// PyJWT's _validate_sub: a present subject must be a string.
fn check_subject(claims: &JsonFields) -> Result<(), Rejection> {
    match claims.get("sub") {
        Some(JsonValue::String(_)) => Ok(()),
        Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::Array(_)
            | JsonValue::Object(_),
        )
        | None => Err(validation_failed("Subject must be a string")),
    }
}

// PyJWT's _validate_jti: a present JWT id must be a string.
fn check_jwt_id(claims: &JsonFields) -> Result<(), Rejection> {
    match claims.get("jti") {
        Some(JsonValue::String(_)) | None => Ok(()),
        Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::Array(_)
            | JsonValue::Object(_),
        ) => Err(validation_failed("JWT ID must be a string")),
    }
}
