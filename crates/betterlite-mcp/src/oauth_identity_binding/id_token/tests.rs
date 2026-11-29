#![cfg(test)]

use std::fs;
use std::path::PathBuf;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use betterlite_db::mcp_stored_contracts::JsonValue;
use betterlite_models::utf8_text::decode_replacing_invalid;
use jsonwebtoken::Algorithm;
use rstest::rstest;

use super::algorithm_by_name;
use crate::oauth_identity_binding::id_token::claims::verify_claims;
use crate::oauth_identity_binding::id_token::verify_id_token;
use crate::oauth_identity_binding::jwks::keys_from_document;
use crate::oauth_identity_binding::tests::support::{
    RSA_JWK, TOKEN_EC, TOKEN_ES384, TOKEN_HS256, TOKEN_NONE, TOKEN_PS256, TOKEN_RSA,
    TOKEN_RSA_AUDIENCE_LIST, TOKEN_RSA_BAD_SIGNATURE, TOKEN_RSA_EXPIRED, TOKEN_RSA_MISSING_SUB,
    TOKEN_RSA_NO_KID, TOKEN_RSA_UNKNOWN_KID, TOKEN_RSA_WRONG_AUDIENCE, TOKEN_RSA_WRONG_ISSUER,
    TOKEN_RSA_WRONG_KEY, claims, ec_keys, ec384_keys, json, main_binding, now, rsa_keys,
    rsa_ps_keys,
};
use crate::oauth_identity_binding::{JsonFields, RejectionCode};

const NOW_SECONDS: i64 = 1_800_000_000;
const CLAIMS_JSON: &str = r#"{"iss":"https://issuer.example","aud":"client-1","sub":"user-1","iat":1700000000,"exp":9999999999}"#;
const EC_JWK_WITH_RSA_KID: &str = r#"{"kty":"EC","kid":"rsa-1","crv":"P-256","x":"ClNX6leLxj-TWsDW00uGkWEtBsux48mA337av3SUF2Q","y":"L9kPOWOeJnmgvV7vFVNmhbarOmmpnDIjsed7ELPpH8U"}"#;

fn description(token: &str, keys: &[JsonValue]) -> String {
    let rejection = verify_id_token(token, keys, &main_binding(), now()).unwrap_err();
    rejection.description
}

fn token_with(header_json: &str, payload_json: &str) -> String {
    let encoded_header = URL_SAFE_NO_PAD.encode(header_json);
    let encoded_payload = URL_SAFE_NO_PAD.encode(payload_json);
    format!("{encoded_header}.{encoded_payload}.c2ln")
}

fn valid_claims() -> JsonFields {
    claims(&[
        ("iss", "\"https://issuer.example\""),
        ("exp", "9999999999"),
        ("aud", "\"client-1\""),
        ("sub", "\"user-1\""),
        ("iat", "1700000000"),
        ("email", "\"a@b.c\""),
        ("email_verified", "true"),
    ])
}

#[test]
fn accepts_rs256_and_ps256_tokens() {
    let rsa = verify_id_token(TOKEN_RSA, &rsa_keys(), &main_binding(), now()).unwrap();
    assert_eq!(rsa.get("email"), Some(&json("\"a@b.c\"")));
    let ps = verify_id_token(TOKEN_PS256, &rsa_ps_keys(), &main_binding(), now()).unwrap();
    assert_eq!(ps.get("sub"), Some(&json("\"user-1\"")));
}

#[test]
fn accepts_es256_and_es384_tokens() {
    let es256 = verify_id_token(TOKEN_EC, &ec_keys(), &main_binding(), now()).unwrap();
    assert_eq!(es256.get("email"), Some(&json("\"a@b.c\"")));
    let es384 = verify_id_token(TOKEN_ES384, &ec384_keys(), &main_binding(), now()).unwrap();
    assert_eq!(es384.get("sub"), Some(&json("\"user-1\"")));
}

#[test]
fn rejects_the_alg_none_token() {
    assert_eq!(
        description(TOKEN_NONE, &rsa_keys()),
        "id_token validation failed: The specified alg value is not allowed"
    );
}

#[test]
fn rejects_an_hs256_token() {
    assert_eq!(
        description(TOKEN_HS256, &rsa_keys()),
        "id_token validation failed: The specified alg value is not allowed"
    );
}

#[rstest]
#[case::eddsa("EdDSA")]
#[case::es512("ES512")]
#[test]
fn rejects_eddsa_and_es512_tokens(#[case] algorithm: &str) {
    let token = token_with(
        &format!(r#"{{"alg":"{algorithm}","kid":"rsa-1","typ":"JWT"}}"#),
        CLAIMS_JSON,
    );
    assert_eq!(
        description(&token, &rsa_keys()),
        "id_token validation failed: The specified alg value is not allowed"
    );
}

#[test]
fn rejects_a_tampered_signature() {
    assert_eq!(
        description(TOKEN_RSA_BAD_SIGNATURE, &rsa_keys()),
        "id_token validation failed: InvalidSignature"
    );
}

#[test]
fn rejects_a_key_from_another_algorithm_family() {
    let ed_key = json(
        r#"{"kty":"OKP","kid":"rsa-1","crv":"Ed25519","x":"11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo"}"#,
    );
    let oct_key = json(r#"{"kty":"oct","kid":"rsa-1","k":"c2VjcmV0"}"#);
    let expected = "id_token validation failed: InvalidKeyFormat";
    assert_eq!(description(TOKEN_RSA_WRONG_KEY, &ec_keys()), expected);
    assert_eq!(description(TOKEN_RSA, &[ed_key]), expected);
    assert_eq!(description(TOKEN_RSA, &[oct_key]), expected);
}

#[test]
fn takes_the_first_key_when_the_header_has_no_kid() {
    let mut keys = ec_keys();
    keys.push(json(RSA_JWK));
    assert_eq!(
        description(TOKEN_RSA_NO_KID, &keys),
        "id_token validation failed: InvalidKeyFormat"
    );
    verify_id_token(TOKEN_RSA_NO_KID, &rsa_keys(), &main_binding(), now()).unwrap();
}

#[test]
fn selects_the_first_key_with_the_matching_kid() {
    let mut keys = ec_keys();
    keys.push(json(RSA_JWK));
    let verified = verify_id_token(TOKEN_RSA, &keys, &main_binding(), now()).unwrap();
    assert_eq!(verified.get("sub"), Some(&json("\"user-1\"")));
    let mixed_keys = vec![json(EC_JWK_WITH_RSA_KID), json(RSA_JWK)];
    assert_eq!(
        description(TOKEN_RSA, &mixed_keys),
        "id_token validation failed: InvalidKeyFormat"
    );
}

#[test]
fn rejects_a_kid_no_key_carries() {
    let rejection =
        verify_id_token(TOKEN_RSA_UNKNOWN_KID, &rsa_keys(), &main_binding(), now()).unwrap_err();
    assert_eq!(
        rejection.description,
        "id_token signing key (kid='missing') not found in the issuer's JWKS"
    );
    assert_eq!(rejection.code, RejectionCode::BindingFailed);
    assert_eq!(
        description(TOKEN_RSA, &[]),
        "id_token signing key (kid='rsa-1') not found in the issuer's JWKS"
    );
    assert_eq!(
        description(TOKEN_RSA_NO_KID, &[]),
        "id_token signing key (kid=None) not found in the issuer's JWKS"
    );
}

#[test]
fn renders_kid_control_and_non_ascii_characters_like_python() {
    let token = token_with(r#"{"alg":"RS256","kid":"\u0001\u00e9'"}"#, CLAIMS_JSON);
    assert_eq!(
        description(&token, &rsa_keys()),
        "id_token signing key (kid='\\x01\u{e9}\\'') not found in the issuer's JWKS"
    );
}

#[rstest]
#[case::not_json("not-json".to_owned())]
#[case::not_base64("!!!.e30.c2ln".to_owned())]
#[case::array_header(token_with("[1]", CLAIMS_JSON))]
#[case::numeric_kid(token_with(r#"{"alg":"RS256","kid":5}"#, CLAIMS_JSON))]
#[case::null_kid(token_with(r#"{"alg":"RS256","kid":null}"#, CLAIMS_JSON))]
#[test]
fn rejects_a_header_that_does_not_parse(#[case] token: String) {
    assert_eq!(
        description(&token, &rsa_keys()),
        "invalid id_token header or issuer signing key"
    );
}

#[rstest]
#[case::crit_exp(token_with(r#"{"alg":"RS256","kid":"rsa-1","crit":["exp"]}"#, CLAIMS_JSON))]
#[case::empty_crit(token_with(r#"{"alg":"RS256","kid":"rsa-1","crit":[]}"#, CLAIMS_JSON))]
#[case::crit_b64(token_with(r#"{"alg":"RS256","kid":"rsa-1","crit":["b64"]}"#, CLAIMS_JSON))]
#[case::numeric_crit(token_with(r#"{"alg":"RS256","kid":"rsa-1","crit":[5]}"#, CLAIMS_JSON))]
#[case::string_crit(token_with(r#"{"alg":"RS256","kid":"rsa-1","crit":"b64"}"#, CLAIMS_JSON))]
#[test]
fn rejects_a_crit_header_pyjwt_does_not_support(#[case] token: String) {
    assert_eq!(
        description(&token, &rsa_keys()),
        "invalid id_token header or issuer signing key"
    );
    let b64 = token_with(
        r#"{"alg":"RS256","kid":"rsa-1","crit":["b64"],"b64":true}"#,
        CLAIMS_JSON,
    );
    assert_eq!(
        description(&b64, &rsa_keys()),
        "id_token validation failed: InvalidSignature"
    );
}

#[test]
fn rejects_a_header_without_an_algorithm() {
    let token = token_with(r#"{"kid":"rsa-1"}"#, CLAIMS_JSON);
    assert_eq!(
        description(&token, &rsa_keys()),
        "id_token validation failed: Algorithm not specified"
    );
}

#[test]
fn rejects_a_non_string_algorithm() {
    let token = token_with(r#"{"alg":5,"kid":"rsa-1"}"#, CLAIMS_JSON);
    assert_eq!(
        description(&token, &rsa_keys()),
        "id_token validation failed: The specified alg value is not allowed"
    );
}

#[rstest]
#[case::rs256("RS256", Algorithm::RS256)]
#[case::rs384("RS384", Algorithm::RS384)]
#[case::rs512("RS512", Algorithm::RS512)]
#[case::ps256("PS256", Algorithm::PS256)]
#[case::ps384("PS384", Algorithm::PS384)]
#[case::ps512("PS512", Algorithm::PS512)]
#[case::es256("ES256", Algorithm::ES256)]
#[case::es384("ES384", Algorithm::ES384)]
#[test]
fn maps_every_allowed_algorithm_name(#[case] name: &str, #[case] algorithm: Algorithm) {
    assert_eq!(algorithm_by_name(name), Some(algorithm));
}

#[rstest]
#[case::kid_only(json(r#"{"kid":"rsa-1"}"#))]
#[case::no_material(json(r#"{"kty":"RSA","kid":"rsa-1"}"#))]
#[case::unknown_kty(json(r#"{"kty":"XYZ","kid":"rsa-1"}"#))]
#[case::bad_components(json(r#"{"kty":"RSA","kid":"rsa-1","n":"!!","e":"AQAB"}"#))]
#[test]
fn rejects_a_selected_key_that_is_not_a_jwk(#[case] key: JsonValue) {
    let string_key = json("\"rsa-1\"");
    assert_eq!(
        description(TOKEN_RSA_NO_KID, &[string_key]),
        "invalid id_token header or issuer signing key"
    );
    assert_eq!(
        description(TOKEN_RSA, &[key]),
        "invalid id_token header or issuer signing key"
    );
}

#[test]
fn rejects_an_expired_token() {
    assert_eq!(
        description(TOKEN_RSA_EXPIRED, &rsa_keys()),
        "id_token validation failed: Signature has expired"
    );
}

#[test]
fn rejects_a_token_for_another_issuer() {
    assert_eq!(
        description(TOKEN_RSA_WRONG_ISSUER, &rsa_keys()),
        "id_token validation failed: Invalid issuer"
    );
}

#[test]
fn rejects_a_token_for_another_audience() {
    assert_eq!(
        description(TOKEN_RSA_WRONG_AUDIENCE, &rsa_keys()),
        "id_token validation failed: Audience doesn't match"
    );
}

#[test]
fn accepts_a_token_with_one_of_several_audiences() {
    verify_id_token(TOKEN_RSA_AUDIENCE_LIST, &rsa_keys(), &main_binding(), now()).unwrap();
}

#[test]
fn rejects_a_token_missing_a_required_claim() {
    assert_eq!(
        description(TOKEN_RSA_MISSING_SUB, &rsa_keys()),
        "id_token validation failed: Token is missing the \"sub\" claim"
    );
}

#[rstest]
#[case::issuer("iss")]
#[case::expiry("exp")]
#[case::audience("aud")]
#[case::subject("sub")]
#[case::issued_at("iat")]
#[test]
fn requires_every_required_claim(#[case] claim: &str) {
    let mut missing = valid_claims();
    drop(missing.remove(claim));
    let rejection = verify_claims(&missing, &main_binding(), NOW_SECONDS).unwrap_err();
    assert_eq!(
        rejection.description,
        format!("id_token validation failed: Token is missing the \"{claim}\" claim")
    );
    assert_eq!(rejection.code, RejectionCode::BindingFailed);
    let mut null = valid_claims();
    drop(null.insert(claim.to_owned(), json("null")));
    assert_eq!(
        verify_claims(&null, &main_binding(), NOW_SECONDS)
            .unwrap_err()
            .description,
        format!("id_token validation failed: Token is missing the \"{claim}\" claim")
    );
}

#[test]
fn rejects_a_future_issued_at() {
    let mut fields = valid_claims();
    drop(fields.insert("iat".to_owned(), json("1800000001")));
    assert_eq!(
        verify_claims(&fields, &main_binding(), NOW_SECONDS)
            .unwrap_err()
            .description,
        "id_token validation failed: The token is not yet valid (iat)"
    );
    drop(fields.insert("iat".to_owned(), json("1800000000")));
    verify_claims(&fields, &main_binding(), NOW_SECONDS).unwrap();
    drop(fields.insert("iat".to_owned(), json("1800000000.5")));
    verify_claims(&fields, &main_binding(), NOW_SECONDS).unwrap();
    drop(fields.insert("iat".to_owned(), json("1e30")));
    assert_eq!(
        verify_claims(&fields, &main_binding(), NOW_SECONDS)
            .unwrap_err()
            .description,
        "id_token validation failed: The token is not yet valid (iat)"
    );
    drop(fields.insert("iat".to_owned(), json("-1e30")));
    verify_claims(&fields, &main_binding(), NOW_SECONDS).unwrap();
}

#[test]
fn rejects_a_future_not_before() {
    let mut fields = valid_claims();
    verify_claims(&fields, &main_binding(), NOW_SECONDS).unwrap();
    drop(fields.insert("nbf".to_owned(), json("1800000000")));
    verify_claims(&fields, &main_binding(), NOW_SECONDS).unwrap();
    drop(fields.insert("nbf".to_owned(), json("1800000000.9")));
    verify_claims(&fields, &main_binding(), NOW_SECONDS).unwrap();
    drop(fields.insert("nbf".to_owned(), json("1800000001")));
    assert_eq!(
        verify_claims(&fields, &main_binding(), NOW_SECONDS)
            .unwrap_err()
            .description,
        "id_token validation failed: The token is not yet valid (nbf)"
    );
}

#[test]
fn rejects_an_expiry_at_or_before_now() {
    let mut fields = valid_claims();
    drop(fields.insert("exp".to_owned(), json("1800000000")));
    assert_eq!(
        verify_claims(&fields, &main_binding(), NOW_SECONDS)
            .unwrap_err()
            .description,
        "id_token validation failed: Signature has expired"
    );
    drop(fields.insert("exp".to_owned(), json("1800000000.9")));
    assert_eq!(
        verify_claims(&fields, &main_binding(), NOW_SECONDS)
            .unwrap_err()
            .description,
        "id_token validation failed: Signature has expired"
    );
    drop(fields.insert("exp".to_owned(), json("-1e30")));
    assert_eq!(
        verify_claims(&fields, &main_binding(), NOW_SECONDS)
            .unwrap_err()
            .description,
        "id_token validation failed: Signature has expired"
    );
    drop(fields.insert("exp".to_owned(), json("1800000001")));
    verify_claims(&fields, &main_binding(), NOW_SECONDS).unwrap();
    drop(fields.insert("exp".to_owned(), json("1e30")));
    verify_claims(&fields, &main_binding(), NOW_SECONDS).unwrap();
}

#[rstest]
#[case::iat_string("iat", "\"1700000000\"", "Issued At claim (iat) must be an integer.")]
#[case::iat_boolean("iat", "true", "Issued At claim (iat) must be an integer.")]
#[case::nbf_string("nbf", "\"1\"", "Not Before claim (nbf) must be an integer.")]
#[case::nbf_null("nbf", "null", "Not Before claim (nbf) must be an integer.")]
#[case::exp_array("exp", "[1]", "Expiration Time claim (exp) must be an integer.")]
#[case::exp_object("exp", "{\"a\": 1}", "Expiration Time claim (exp) must be an integer.")]
#[test]
fn rejects_a_time_claim_that_is_not_a_number(
    #[case] name: &str,
    #[case] value: &str,
    #[case] message: &str,
) {
    let mut fields = valid_claims();
    drop(fields.insert(name.to_owned(), json(value)));
    assert_eq!(
        verify_claims(&fields, &main_binding(), NOW_SECONDS)
            .unwrap_err()
            .description,
        format!("id_token validation failed: {message}")
    );
}

#[test]
fn rejects_an_issuer_that_is_not_a_string() {
    let mut fields = valid_claims();
    drop(fields.insert("iss".to_owned(), json("5")));
    assert_eq!(
        verify_claims(&fields, &main_binding(), NOW_SECONDS)
            .unwrap_err()
            .description,
        "id_token validation failed: Payload Issuer (iss) must be a string"
    );
}

#[test]
fn rejects_an_issuer_that_differs_from_the_binding() {
    let mut fields = valid_claims();
    drop(fields.insert("iss".to_owned(), json("\"https://other.example\"")));
    assert_eq!(
        verify_claims(&fields, &main_binding(), NOW_SECONDS)
            .unwrap_err()
            .description,
        "id_token validation failed: Invalid issuer"
    );
    drop(fields.insert("iss".to_owned(), json("\"https://issuer.example/\"")));
    assert_eq!(
        verify_claims(&fields, &main_binding(), NOW_SECONDS)
            .unwrap_err()
            .description,
        "id_token validation failed: Invalid issuer"
    );
}

#[rstest]
#[case::empty_string("\"\"")]
#[case::empty_array("[]")]
#[test]
fn rejects_an_empty_audience(#[case] value: &str) {
    let mut fields = valid_claims();
    drop(fields.insert("aud".to_owned(), json(value)));
    assert_eq!(
        verify_claims(&fields, &main_binding(), NOW_SECONDS)
            .unwrap_err()
            .description,
        "id_token validation failed: Audience doesn't match"
    );
}

#[rstest]
#[case::number("5")]
#[case::zero("0")]
#[case::boolean_true("true")]
#[case::boolean_false("false")]
#[case::object("{\"a\": 1}")]
#[case::empty_object("{}")]
#[case::list_with_number("[\"client-1\", 5]")]
#[case::list_with_null("[null]")]
#[test]
fn rejects_an_audience_of_the_wrong_shape(#[case] value: &str) {
    let mut fields = valid_claims();
    drop(fields.insert("aud".to_owned(), json(value)));
    assert_eq!(
        verify_claims(&fields, &main_binding(), NOW_SECONDS)
            .unwrap_err()
            .description,
        "id_token validation failed: Invalid claim format in token"
    );
}

#[rstest]
#[case::other_client("\"other-client\"")]
#[case::two_other_clients("[\"other-client\", \"client-2\"]")]
#[case::list_with_empty("[\"\"]")]
#[test]
fn rejects_an_audience_outside_the_binding(#[case] value: &str) {
    let mut fields = valid_claims();
    drop(fields.insert("aud".to_owned(), json(value)));
    assert_eq!(
        verify_claims(&fields, &main_binding(), NOW_SECONDS)
            .unwrap_err()
            .description,
        "id_token validation failed: Audience doesn't match"
    );
    let mut binding = main_binding();
    binding.audiences.clear();
    assert_eq!(
        verify_claims(&valid_claims(), &binding, NOW_SECONDS)
            .unwrap_err()
            .description,
        "id_token validation failed: Audience doesn't match"
    );
}

#[rstest]
#[case::number("5")]
#[case::array("[]")]
#[case::object("{}")]
#[case::boolean("true")]
#[test]
fn rejects_a_subject_that_is_not_a_string(#[case] value: &str) {
    let mut fields = valid_claims();
    drop(fields.insert("sub".to_owned(), json(value)));
    assert_eq!(
        verify_claims(&fields, &main_binding(), NOW_SECONDS)
            .unwrap_err()
            .description,
        "id_token validation failed: Subject must be a string"
    );
}

#[rstest]
#[case::number("5")]
#[case::null("null")]
#[case::array("[]")]
#[case::object("{}")]
#[case::boolean("true")]
#[test]
fn rejects_a_jwt_id_that_is_not_a_string(#[case] value: &str) {
    let mut with_jti = valid_claims();
    drop(with_jti.insert("jti".to_owned(), json("\"j-1\"")));
    verify_claims(&with_jti, &main_binding(), NOW_SECONDS).unwrap();
    let mut fields = valid_claims();
    drop(fields.insert("jti".to_owned(), json(value)));
    assert_eq!(
        verify_claims(&fields, &main_binding(), NOW_SECONDS)
            .unwrap_err()
            .description,
        "id_token validation failed: JWT ID must be a string"
    );
}

#[rstest]
#[test]
fn replays_the_id_token_corpus(#[files("fuzz/corpus/oauth_id_token/*")] path: PathBuf) {
    let bytes = fs::read(path).expect("reads the corpus file");
    let text = decode_replacing_invalid(&bytes);
    drop(verify_id_token(&text, &rsa_keys(), &main_binding(), now()));
    if let Ok(document) = serde_json::from_slice::<JsonValue>(&bytes) {
        drop(keys_from_document(&document, "https://issuer.example/jwks"));
    }
}
