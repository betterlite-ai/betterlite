#![no_main]

use betterlite_db::mcp_stored_contracts::JsonValue;
use betterlite_mcp::oauth_identity_binding::id_token::verify_id_token;
use betterlite_mcp::oauth_identity_binding::jwks::keys_from_document;
use betterlite_mcp::server_record::MCPOAuthIdentityBinding;
use betterlite_mcp::server_record::binding::{BindingMode, CallerField};
use betterlite_models::utf8_text::decode_replacing_invalid;
use chrono::DateTime;
use libfuzzer_sys::fuzz_target;
use std::slice::from_ref;

// The throwaway RSA key the id_token tests sign with, so the corpus's valid token reaches the claim checks.
const RSA_JWK: &str = concat!(
    r#"{"kty":"RSA","kid":"rsa-1","alg":"RS256","use":"sig","n":"x2HII2OVbb-AEXpFif8GM_l_P9alE6kB3rG3eU3vWV8Lg8kkFld7TK3cCpHd4u0Cocf4xnRrWgj18qOO5egnj8cRA6rLI0YeaRC8KZBfSnz0n7lA5k6WPCxhtTi1EDK-V6rSUdEpEwdmua0xDREusfFd13KQPeHJEb9O"#,
    r#"TNaw-gxHl9T9s_LQ_DMuJgkT0bMPNINjmxpWjL__p_X7LCT2QeGiOP5egl5f-4mELAT--7-8DofHI1V5mQOYgJNe9yz-JTH-kiDxSuvpjfaQyRPcKgz6olOurAoykjC5XQG6AwkTlsVfMF1pas0zj5-CDgi6wcJHuesl-9UCWLhmjONKYQ","e":"AQAB"}"#
);
const JWKS_URL: &str = "https://issuer.example/jwks";
const NOW_SECONDS: i64 = 1_800_000_000;

fn binding() -> MCPOAuthIdentityBinding {
    MCPOAuthIdentityBinding {
        mode: BindingMode::Enforce,
        issuer: "https://issuer.example".to_owned(),
        jwks_url: Some(JWKS_URL.to_owned()),
        audiences: vec!["client-1".to_owned()],
        principal_claim: "email".to_owned(),
        caller_field: CallerField::UserEmail,
        require_email_verified: true,
    }
}

fuzz_target!(|bytes: &[u8]| {
    let Some(now) = DateTime::from_timestamp(NOW_SECONDS, 0) else {
        return;
    };
    let text = decode_replacing_invalid(bytes);
    let Ok(key) = serde_json::from_str::<JsonValue>(RSA_JWK) else {
        return;
    };
    let _verified = verify_id_token(&text, from_ref(&key), &binding(), now);
    let Ok(document) = serde_json::from_slice::<JsonValue>(bytes) else {
        return;
    };
    let _keys = keys_from_document(&document, JWKS_URL);
});
