#![cfg(test)]

use betterlite_auth::auth_backend_dispatch::claims::VerifiedClaims;
use betterlite_auth::jwt_claims::TypedValue;
use betterlite_auth::jwt_claims::settings::JwtAuthSettings;
use betterlite_auth::jwt_key_resolution::claims::claim_value;

#[test]
fn verified_claim_document_reaches_key_mapping() {
    let document: TypedValue = serde_json::from_str(
        r#"{"iss":"https://issuer.example","client":{"id":"registered-client"}}"#,
    )
    .unwrap();
    let verified = VerifiedClaims::new(document.clone(), JwtAuthSettings::default(), Vec::new());
    let readable: &TypedValue = verified.as_ref();
    assert_eq!(readable, &document);
    let mapped = claim_value(readable, "client.id").unwrap().unwrap();
    let expected: TypedValue = serde_json::from_str(r#""registered-client""#).unwrap();
    assert_eq!(mapped, expected);
    assert_eq!(claim_value(readable, "missing").unwrap(), None);
}
