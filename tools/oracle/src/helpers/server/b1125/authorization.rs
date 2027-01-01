use crate::websocket_oracle::WebSocketCase;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode};
use serde::Deserialize;

#[path = "authorization/tests.rs"]
mod tests;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceAccount {
    email: String,
    key_id: String,
    modulus: String,
    exponent: String,
    scope: String,
}

#[derive(Deserialize)]
struct Claims {
    scope: String,
}

pub(super) fn matches(case: &WebSocketCase, header: Option<&str>) -> bool {
    let Some(account) = &case.expected_upstream_jwt else {
        return header == case.expected_upstream_auth.as_deref();
    };
    let Some(token) = header.and_then(|value| value.strip_prefix("Bearer ")) else {
        return false;
    };
    case.expected_upstream_auth.is_none() && account.accepts(token)
}

impl ServiceAccount {
    // Both Google SDKs sign locally, with different clock skew allowances for the time claims.
    fn accepts(&self, token: &str) -> bool {
        let Ok(key) = DecodingKey::from_rsa_components(&self.modulus, &self.exponent) else {
            return false;
        };
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_required_spec_claims(&["exp", "iss", "sub"]);
        validation.set_issuer(&[self.email.as_str()]);
        validation.sub = Some(self.email.clone());
        decode::<Claims>(token, &key, &validation).is_ok_and(|verified| {
            verified.header.kid.as_deref() == Some(self.key_id.as_str())
                && verified.claims.scope == self.scope
        })
    }
}
