use std::cmp::Ordering;

use betterlite_db::mcp_stored_contracts::JsonValue;
use serde_json::Number;

use crate::oauth_identity_binding::{JsonFields, MCPOAuthIdentityBinding, Rejection};

const REQUIRED_CLAIMS: [&str; 5] = ["iss", "exp", "aud", "sub", "iat"];

#[derive(Clone, Copy)]
enum TimeRule {
    NotFuture,
    Expired,
}

const IAT_CLAIM: (&str, &str, &str, TimeRule) = (
    "iat",
    "Issued At claim (iat) must be an integer.",
    "The token is not yet valid (iat)",
    TimeRule::NotFuture,
);

const NBF_CLAIM: (&str, &str, &str, TimeRule) = (
    "nbf",
    "Not Before claim (nbf) must be an integer.",
    "The token is not yet valid (nbf)",
    TimeRule::NotFuture,
);

const EXP_CLAIM: (&str, &str, &str, TimeRule) = (
    "exp",
    "Expiration Time claim (exp) must be an integer.",
    "Signature has expired",
    TimeRule::Expired,
);

// PyJWT's claim order and messages, after the signature: required claims, iat, nbf, exp, iss, aud, sub, jti.
pub(super) fn verify_claims(
    claims: &JsonFields,
    binding: &MCPOAuthIdentityBinding,
    now: i64,
) -> Result<(), Rejection> {
    require_claims(claims)?;
    check_time_claims(claims, now)?;
    check_issuer(claims, binding)?;
    check_audience(claims, binding)?;
    if !matches!(claims.get("sub"), Some(JsonValue::String(_))) {
        return Err(Rejection::binding_failed(
            "id_token validation failed: Subject must be a string".to_owned(),
        ));
    }
    if let Some(jwt_id) = claims.get("jti")
        && !matches!(jwt_id, JsonValue::String(_))
    {
        return Err(Rejection::binding_failed(
            "id_token validation failed: JWT ID must be a string".to_owned(),
        ));
    }
    Ok(())
}

// PyJWT's _validate_required_claims: a claim that is absent or null is missing.
fn require_claims(claims: &JsonFields) -> Result<(), Rejection> {
    let missing = REQUIRED_CLAIMS.into_iter().find(|claim| {
        claims
            .get(*claim)
            .is_none_or(|value| matches!(value, JsonValue::Null))
    });
    match missing {
        Some(claim) => Err(Rejection::binding_failed(format!(
            "id_token validation failed: Token is missing the \"{claim}\" claim"
        ))),
        None => Ok(()),
    }
}

// PyJWT's _validate_iat, _validate_nbf and _validate_exp in claim order; nbf is checked only when present.
fn check_time_claims(claims: &JsonFields, now: i64) -> Result<(), Rejection> {
    check_time_claim(claims, IAT_CLAIM, now)?;
    if claims.contains_key("nbf") {
        check_time_claim(claims, NBF_CLAIM, now)?;
    }
    check_time_claim(claims, EXP_CLAIM, now)?;
    Ok(())
}

fn check_time_claim(
    claims: &JsonFields,
    claim: (&str, &str, &str, TimeRule),
    now: i64,
) -> Result<(), Rejection> {
    let (name, message, failure, rule) = claim;
    let order = claim_time_order(claims, name, message, now)?;
    let rejected = match rule {
        TimeRule::NotFuture => order == Ordering::Greater,
        TimeRule::Expired => order != Ordering::Greater,
    };
    if rejected {
        return Err(Rejection::binding_failed(format!(
            "id_token validation failed: {failure}"
        )));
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
        return Err(Rejection::binding_failed(format!(
            "id_token validation failed: {message}"
        )));
    };
    seconds_order(number, now)
        .ok_or_else(|| Rejection::binding_failed(format!("id_token validation failed: {message}")))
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
        return Err(Rejection::binding_failed(
            "id_token validation failed: Token is missing the \"iss\" claim".to_owned(),
        ));
    };
    let JsonValue::String(issuer_text) = issuer else {
        return Err(Rejection::binding_failed(
            "id_token validation failed: Payload Issuer (iss) must be a string".to_owned(),
        ));
    };
    if issuer_text.as_str() != binding.issuer.as_str() {
        return Err(Rejection::binding_failed(
            "id_token validation failed: Invalid issuer".to_owned(),
        ));
    }
    Ok(())
}

// PyJWT's _validate_aud: a string or a list of strings, one of them in the binding's list.
fn check_audience(claims: &JsonFields, binding: &MCPOAuthIdentityBinding) -> Result<(), Rejection> {
    let Some(audience) = claims.get("aud") else {
        return Err(Rejection::binding_failed(
            "id_token validation failed: Token is missing the \"aud\" claim".to_owned(),
        ));
    };
    let token_audiences: Vec<&str> = match audience {
        JsonValue::String(name) => vec![name.as_str()],
        JsonValue::Array(names) => {
            let mut collected = Vec::with_capacity(names.len());
            for name in names {
                let JsonValue::String(text) = name else {
                    return Err(Rejection::binding_failed(
                        "id_token validation failed: Invalid claim format in token".to_owned(),
                    ));
                };
                collected.push(text.as_str());
            }
            collected
        }
        JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Object(_) => {
            return Err(Rejection::binding_failed(
                "id_token validation failed: Invalid claim format in token".to_owned(),
            ));
        }
    };
    let matched = binding
        .audiences
        .iter()
        .any(|expected| token_audiences.contains(&expected.as_str()));
    if !matched {
        return Err(Rejection::binding_failed(
            "id_token validation failed: Audience doesn't match".to_owned(),
        ));
    }
    Ok(())
}
