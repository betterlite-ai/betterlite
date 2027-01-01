#![cfg(test)]

use betterlite_mcp::server_payload::request::UpdateMCPServerRequest;
use betterlite_secrets::secret_codec::Algorithm;
use rstest::rstest;

use super::oversized;

#[rstest]
#[case::combined_credentials(
    Algorithm::XSalsa20Poly1305,
    "credentials",
    r#"{"auth_value":"VALUE","client_id":"VALUE","aws_access_key_id":"VALUE","aws_secret_access_key":"VALUE","aws_session_token":"VALUE","scopes":["read"]}"#,
    0x0002_662a
)]
#[case::credential_blob(
    Algorithm::XSalsa20Poly1305,
    "credentials",
    r#"{"client_secret":"VALUE","audience":"separate column"}"#,
    0x000b_ffc9
)]
#[case::aes_credential(
    Algorithm::Aes256Gcm,
    "credentials",
    r#"{"client_private_key":"VALUE"}"#,
    0x000b_ffcc
)]
#[case::legacy_map(
    Algorithm::XSalsa20Poly1305,
    "env",
    r#"{"REGION":"VALUE"}"#,
    0x000b_ffc5
)]
#[case::aes_map(
    Algorithm::Aes256Gcm,
    "static_headers",
    r#"{"REGION":"VALUE"}"#,
    0x000b_ffcb
)]
#[case::legacy_value(
    Algorithm::XSalsa20Poly1305,
    "env_vars",
    r#"[{"name":"REGION","value":"VALUE"}]"#,
    0x000b_ffd8
)]
#[case::aes_value(
    Algorithm::Aes256Gcm,
    "env_vars",
    r#"[{"name":"REGION","scope":"global","value":"VALUE"}]"#,
    0x000b_ffe4
)]
fn ciphertext_limits_include_padding_and_json_wrappers(
    #[case] algorithm: Algorithm,
    #[case] field: &str,
    #[case] template: &str,
    #[case] capacity: usize,
) {
    let payload = |length| {
        let value = template.replace("VALUE", &"x".repeat(length));
        let json = format!(r#"{{"server_id":"docs","{field}":{value}}}"#);
        serde_json::from_str::<UpdateMCPServerRequest>(&json).unwrap()
    };
    assert_eq!(oversized(&payload(capacity), algorithm).unwrap(), None);
    let over = payload(capacity.checked_add(1).unwrap());
    assert_eq!(oversized(&over, algorithm).unwrap(), Some(field));
}
