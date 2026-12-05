#![cfg(test)]

use super::Error;
use super::resolution::{LegacyState, choose_headers, legacy_source};
use super::stdio::stdio_config;
use crate::mcp::upstream_auth::Headers;
use betterlite_config::sections::mcp_env_values::PayloadRules;
use betterlite_mcp::credential_contracts::auth_spec::{AuthResolution, AuthSpecKind};
use betterlite_mcp::server_payload::rules::MCP_STDIO_DISABLED_MESSAGE;
use betterlite_mcp::server_record::MCPServer;
use rstest::rstest;
use secrecy::SecretString;

fn server(command: &str) -> MCPServer {
    let mut record: MCPServer =
        serde_json::from_str(r#"{"server_id":"s","name":"sample","transport":"stdio","args":[]}"#)
            .unwrap();
    record.fields.command = Some(command.to_owned());
    record
}

#[rstest]
#[case::exe("/bin/NPX.EXE")]
#[case::cmd("/bin/NpX.cmd")]
#[case::bat("npx.bat")]
#[case::com("npx.com")]
#[case::plain("npx")]
fn stdio_accepts_basename(#[case] command: &str) {
    let mut policy = PayloadRules::default().stdio;
    policy.enabled = true;
    let mut env = Some(Headers::new());
    let config = stdio_config(&server(command), &policy, &mut env, "/cache")
        .unwrap()
        .unwrap();
    assert_eq!(config.command, command);
    assert_eq!(
        config.env.unwrap().get("NPM_CONFIG_CACHE").unwrap(),
        "/cache"
    );
    assert!(env.unwrap().contains_key("NPM_CONFIG_CACHE"));
}

#[test]
fn stdio_rejects_disabled_and_unlisted_commands() {
    let mut policy = PayloadRules::default().stdio;
    let disabled = stdio_config(&server("npx"), &policy, &mut None, "/cache").unwrap_err();
    assert!(matches!(disabled, Error::Forbidden(_)));
    assert_eq!(disabled.response().status_code, 403);
    assert_eq!(disabled.to_string(), MCP_STDIO_DISABLED_MESSAGE);
    policy.enabled = true;
    let refused = stdio_config(&server("sh"), &policy, &mut None, "/cache").unwrap_err();
    assert_eq!(
        refused.to_string(),
        "MCP stdio command 'sh' is not in the allowlist (['deno', 'docker', 'node', 'npx', 'python', 'python3', 'uvx']). Add it to LITELLM_MCP_STDIO_EXTRA_COMMANDS to allow this command."
    );
}

#[test]
fn stdio_preserves_cache_and_optional_configuration() {
    let mut policy = PayloadRules::default().stdio;
    policy.enabled = true;
    let mut record = server("npx");
    let mut env = Some(Headers::from([(
        "NPM_CONFIG_CACHE".to_owned(),
        SecretString::from("custom"),
    )]));
    let config = stdio_config(&record, &policy, &mut env, "/cache")
        .unwrap()
        .unwrap();
    assert_eq!(
        config.env.unwrap().get("NPM_CONFIG_CACHE").unwrap(),
        "custom"
    );
    assert!(
        stdio_config(&record, &policy, &mut None, "/cache")
            .unwrap()
            .unwrap()
            .env
            .is_none()
    );
    record.fields.args = None;
    assert!(
        stdio_config(&record, &policy, &mut None, "/cache")
            .unwrap()
            .is_none()
    );
    record.fields.command = None;
    assert!(
        stdio_config(&record, &policy, &mut None, "/cache")
            .unwrap()
            .is_none()
    );
}

#[rstest]
#[case::aws((true, true, true), AuthResolution::AwsSigv4)]
#[case::header((false, true, true), AuthResolution::ExtraHeaders)]
#[case::request((false, false, true), AuthResolution::PerRequestHeader)]
#[case::static_token((false, false, false), AuthResolution::StaticToken)]
fn legacy_precedence(#[case] state: (bool, bool, bool), #[case] expected: AuthResolution) {
    let (aws, occupied, supplied) = state;
    let headers = if occupied {
        Headers::from([("aUtHoRiZaTiOn".to_owned(), SecretString::from("caller"))])
    } else {
        Headers::new()
    };
    assert_eq!(
        legacy_source(
            LegacyState {
                aws,
                supplied,
                value: true
            },
            &headers,
            None
        ),
        expected
    );
    assert_eq!(
        legacy_source(
            LegacyState {
                aws: false,
                supplied: false,
                value: false
            },
            &Headers::new(),
            None
        ),
        AuthResolution::NoAuth
    );
    assert_eq!(
        legacy_source(
            LegacyState {
                aws: false,
                supplied: false,
                value: false
            },
            &Headers::from([("Other".to_owned(), SecretString::from("v"))]),
            None
        ),
        AuthResolution::ExtraHeaders
    );
}

#[rstest]
#[case::exchange(AuthSpecKind::TokenExchange, true)]
#[case::oauth(AuthSpecKind::AuthorizationCode, true)]
#[case::id_jag(AuthSpecKind::IdJag, true)]
#[case::m2m(AuthSpecKind::ClientCredentials, true)]
#[case::key(AuthSpecKind::ApiKey, false)]
#[case::passthrough(AuthSpecKind::Passthrough, false)]
#[case::none(AuthSpecKind::None, false)]
#[case::aws(AuthSpecKind::AwsSigv4, false)]
fn v2_header_ownership(#[case] kind: AuthSpecKind, #[case] authoritative: bool) {
    let mut headers = Headers::from([
        ("authorization".to_owned(), SecretString::from("caller")),
        ("Other".to_owned(), SecretString::from("kept")),
    ]);
    let (keep, source) = choose_headers(
        kind,
        Some("Authorization"),
        AuthResolution::StaticToken,
        &mut headers,
    );
    assert_eq!(keep, authoritative);
    assert_eq!(headers.contains_key("authorization"), !authoritative);
    assert!(headers.contains_key("Other"));
    assert_eq!(
        source,
        if authoritative {
            AuthResolution::StaticToken
        } else {
            AuthResolution::ExtraHeaders
        }
    );
    let (keep_other, _) = choose_headers(
        kind,
        Some("Different"),
        AuthResolution::StaticToken,
        &mut headers,
    );
    assert!(keep_other);
    assert_eq!(
        choose_headers(kind, None, AuthResolution::NoAuth, &mut headers),
        (true, AuthResolution::ExtraHeaders)
    );
    assert_eq!(
        choose_headers(kind, None, AuthResolution::NoAuth, &mut Headers::new()),
        (true, AuthResolution::NoAuth)
    );
}

mod callbacks;
mod creation;
mod credentials;
mod headers;
mod settings;
mod support;
