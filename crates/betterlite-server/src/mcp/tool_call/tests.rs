#![cfg(test)]

use super::error::CallError;
use super::headers::{HeaderInput, prepare_headers, select_credential};
use super::limits::CallLimits;
use super::resolve::{Lookup, resolve_server};
use crate::mcp::upstream_auth::Headers;
use betterlite_config::sections::mcp_env_values::PayloadRules;
use betterlite_db::mcp_stored_contracts::{MCPAuth, MCPTransport};
use betterlite_mcp::credentials::AuthValue;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
use betterlite_mcp::registry::tool_owner::ToolOwners;
use betterlite_mcp::server_payload::rules::MCP_STDIO_DISABLED_MESSAGE;
use betterlite_mcp::server_record::{MCPServer, OAuth2Flow};
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;
use std::fs::read_to_string;
use std::sync::Arc;
use tempfile::NamedTempFile;
use tokio::sync::Semaphore;
use tracing::subscriber::set_default;

fn server() -> MCPServer {
    serde_json::from_str(
        r#"{"server_id":"one","name":"My Server","alias":"alias","transport":"http"}"#,
    )
    .unwrap()
}

fn headers(entries: &[(&str, &str)]) -> Headers {
    entries
        .iter()
        .map(|(name, value)| ((*name).to_owned(), SecretString::from((*value).to_owned())))
        .collect()
}

fn registry(record: MCPServer) -> ServerRegistry {
    ServerRegistry::new(
        RegistrySettings {
            public_mcp_servers: Vec::new(),
            public_hub_strict: false,
            internal_ip_ranges: None,
        },
        vec![record],
        Vec::new(),
    )
}

#[test]
fn header_order_and_protected_authorization() {
    let mut record = server();
    record.fields.extra_headers = Some(vec!["X-Trace".to_owned()]);
    let raw = vec![(
        "x-trace".to_owned(),
        SecretString::from("inbound".to_owned()),
    )];
    let supplied = AuthValue::Text(SecretString::from("credential".to_owned()));
    let static_values = headers(&[("X-Trace", "static"), ("X-Static", "kept")]);
    let hook = headers(&[("X-Trace", "hook"), ("authorization", "untrusted")]);
    let input = HeaderInput {
        server: &record,
        credential: Some(&supplied),
        oauth: None,
        raw: &raw,
        auth: None,
    };
    assert_eq!(
        prepare_headers(&input, None, None).unwrap()["X-Trace"].expose_secret(),
        "inbound"
    );
    let built = prepare_headers(&input, Some(&static_values), Some(&hook)).unwrap();
    assert_eq!(built["X-Trace"].expose_secret(), "hook");
    assert_eq!(built["X-Static"].expose_secret(), "kept");
    assert_eq!(built.len(), 2);
    record.fields.auth_type = Some(MCPAuth::ApiKey);
    let api_key = HeaderInput {
        server: &record,
        credential: Some(&supplied),
        oauth: None,
        raw: &raw,
        auth: None,
    };
    assert_eq!(
        prepare_headers(&api_key, None, Some(&hook)).unwrap()["authorization"].expose_secret(),
        "untrusted"
    );
}

#[test]
fn resolves_owned_tool_and_refuses_name_only_unknown() {
    let registry = registry(server());
    let owners = ToolOwners {
        mapping: BTreeMap::from([("alias-work".to_owned(), "alias".to_owned())]),
    };
    let policy = PrefixPolicy {
        separator: "-".to_owned(),
        short_prefix_enabled: false,
    };
    let stdio = PayloadRules::default().stdio;
    let lookup = Lookup {
        registry: &registry,
        owners: &owners,
        policy: &policy,
        stdio: &stdio,
    };
    let owned = resolve_server(&lookup, "alias", "work").unwrap();
    assert_eq!(owned.fields.server_id, "one");
    let by_name = resolve_server(&lookup, "My_Server", "work").unwrap();
    assert_eq!(by_name.fields.server_id, "one");
    let unknown = resolve_server(&lookup, "alias", "unknown").unwrap_err();
    assert_eq!(unknown.to_string(), "Tool unknown not found");
    let missing = resolve_server(&lookup, "missing", "work").unwrap_err();
    assert_eq!(missing.to_string(), "Tool work not found");
}

#[tokio::test]
async fn limits_reuse_resize_disable_and_release() {
    let limits = CallLimits::default();
    let first = limits.semaphore("one", Some(1)).unwrap().unwrap();
    let same = limits.semaphore("one", Some(1)).unwrap().unwrap();
    assert!(Arc::ptr_eq(&first, &same));
    let held = Arc::clone(&first).acquire_owned().await.unwrap();
    same.try_acquire().unwrap_err();
    drop(held);
    assert_eq!(same.available_permits(), 1);
    let resized = limits.semaphore("one", Some(2)).unwrap().unwrap();
    assert!(!Arc::ptr_eq(&first, &resized));
    assert_eq!(resized.available_permits(), 2);
    let other = limits.semaphore("two", Some(1)).unwrap().unwrap();
    assert!(!Arc::ptr_eq(&first, &other));
    assert!(limits.semaphore("one", None).unwrap().is_none());
    assert!(limits.semaphore("one", Some(0)).unwrap().is_none());
    assert!(limits.semaphore("one", Some(-1)).unwrap().is_none());
}

mod retry;

mod credentials;

mod integration;
mod setup;

mod openapi;

#[rstest::rstest]
#[case::ordinary(None, (false, false, false), false)]
#[case::oauth(Some(MCPAuth::Oauth2), (false, true, true), false)]
#[case::migrated(Some(MCPAuth::Oauth2), (false, false, true), false)]
#[case::m2m(Some(MCPAuth::Oauth2), (true, false, false), false)]
#[case::forwarded(Some(MCPAuth::TruePassthrough), (false, false, true), true)]
#[case::delegated(Some(MCPAuth::OauthDelegate), (false, false, true), false)]
#[case::obo(Some(MCPAuth::Oauth2TokenExchange), (false, false, false), false)]
#[case::jag(Some(MCPAuth::Oauth2IdJag), (false, false, false), false)]
fn header_auth_modes(
    #[case] auth_type: Option<MCPAuth>,
    #[case] choices: (bool, bool, bool),
    #[case] keeps_authorization: bool,
) {
    let (machine, delegated, forwards) = choices;
    let mut record = server();
    record.fields.auth_type = auth_type;
    record.fields.delegate_auth_to_upstream = delegated;
    if machine {
        record.fields.oauth2_flow = Some(OAuth2Flow::ClientCredentials);
    }
    let oauth = headers(&[("Authorization", "Bearer oauth"), ("X-OAuth", "oauth")]);
    let input = HeaderInput {
        server: &record,
        credential: None,
        oauth: Some(&oauth),
        raw: &[],
        auth: None,
    };
    let built = prepare_headers(&input, None, None).unwrap();
    assert_eq!(built.contains_key("X-OAuth"), forwards);
    assert_eq!(built.contains_key("Authorization"), keeps_authorization);
}

#[test]
fn header_slot_protection_and_per_server_precedence() {
    let record = server();
    let global = SecretString::from("global".to_owned());
    let per_server = BTreeMap::from([(
        "ALIAS".to_owned(),
        headers(&[("Authorization", "upstream")]),
    )]);
    let selected = select_credential(&record, Some(&per_server), Some(&global)).unwrap();
    let AuthValue::Headers(values) = &selected else {
        panic!("expected per server headers");
    };
    assert_eq!(values["Authorization"].expose_secret(), "upstream");
    let hook = headers(&[("authorization", "hook"), ("X-Hook", "kept")]);
    let base = HeaderInput {
        server: &record,
        credential: Some(&selected),
        oauth: None,
        raw: &[],
        auth: None,
    };
    assert_eq!(prepare_headers(&base, None, Some(&hook)).unwrap().len(), 1);
    let empty = AuthValue::Headers(Headers::new());
    let available = HeaderInput {
        credential: Some(&empty),
        ..base
    };
    assert_eq!(
        prepare_headers(&available, None, Some(&hook))
            .unwrap()
            .len(),
        2
    );
    let static_values = headers(&[("AUTHORIZATION", "static")]);
    assert_eq!(
        prepare_headers(&available, Some(&static_values), Some(&hook))
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn global_credential_is_used_only_without_a_server_match() {
    let record = server();
    let global = SecretString::from("global".to_owned());
    let AuthValue::Text(fallback) =
        select_credential(&record, Some(&BTreeMap::new()), Some(&global)).unwrap()
    else {
        panic!("expected global");
    };
    assert_eq!(fallback.expose_secret(), "global");
    assert!(select_credential(&record, None, None).is_none());
}

#[test]
fn lookup_stdio_and_bare_fallback_respect_server_constraint() {
    let mut record = server();
    record.fields.transport = MCPTransport::Stdio;
    let registry = registry(record);
    let owners = ToolOwners {
        mapping: BTreeMap::from([("work".to_owned(), "alias".to_owned())]),
    };
    let policy = PrefixPolicy::default();
    let mut stdio = PayloadRules::default().stdio;
    stdio.enabled = false;
    let mut lookup = Lookup {
        registry: &registry,
        owners: &owners,
        policy: &policy,
        stdio: &stdio,
    };
    let response = resolve_server(&lookup, "alias", "absent")
        .unwrap_err()
        .http_response()
        .unwrap()
        .unwrap();
    assert_eq!(response.status, 403);
    assert_eq!(
        serde_json::from_value::<String>(response.detail).unwrap(),
        MCP_STDIO_DISABLED_MESSAGE
    );
    let mut enabled = stdio.clone();
    enabled.enabled = true;
    lookup.stdio = &enabled;
    let unnamed = resolve_server(&lookup, "", "work").unwrap();
    let named = resolve_server(&lookup, "alias", "work").unwrap();
    assert_eq!(unnamed.fields.server_id, "one");
    assert_eq!(named.fields.server_id, "one");
    resolve_server(&lookup, "other", "work").unwrap_err();
    resolve_server(&lookup, "alias", "absent").unwrap_err();
}

#[test]
fn limits_reject_unrepresentable_counts_without_panicking() {
    let limits = CallLimits::default();
    let maximum = i64::try_from(Semaphore::MAX_PERMITS).unwrap();
    assert_eq!(
        limits
            .semaphore("max", Some(maximum))
            .unwrap()
            .unwrap()
            .available_permits(),
        Semaphore::MAX_PERMITS
    );
    limits
        .semaphore("max", Some(maximum.checked_add(1).unwrap()))
        .unwrap_err();
}

#[test]
fn forwarded_oauth_survives_when_admission_credential_is_separate() {
    let mut record = server();
    record.fields.auth_type = Some(MCPAuth::TruePassthrough);
    record.fields.extra_headers = Some(vec!["X-Trace".to_owned(), "Authorization".to_owned()]);
    let oauth = headers(&[("Authorization", "Bearer oauth"), ("X-OAuth", "kept")]);
    let raw = vec![
        (
            "x-litellm-api-key".to_owned(),
            SecretString::from("sk-gateway".to_owned()),
        ),
        (
            "Authorization".to_owned(),
            SecretString::from("Bearer upstream".to_owned()),
        ),
    ];
    let input = HeaderInput {
        server: &record,
        credential: None,
        oauth: Some(&oauth),
        raw: &raw,
        auth: None,
    };
    let outgoing = prepare_headers(&input, None, None).unwrap();
    assert_eq!(outgoing["Authorization"].expose_secret(), "Bearer upstream");
    assert_eq!(outgoing["X-OAuth"].expose_secret(), "kept");
    assert!(!outgoing.contains_key("X-Trace"));
    assert!(
        prepare_headers(
            &HeaderInput {
                oauth: None,
                raw: &[],
                ..input
            },
            None,
            None
        )
        .unwrap()
        .is_empty()
    );
}

#[test]
fn hook_authorization_warning_requires_an_injected_authorization() {
    let log = NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(Arc::new(log.reopen().unwrap()))
        .finish();
    let guard = set_default(subscriber);
    let record = server();
    let credential = AuthValue::Text(SecretString::from("private".to_owned()));
    let input = HeaderInput {
        server: &record,
        credential: Some(&credential),
        oauth: None,
        raw: &[],
        auth: None,
    };
    prepare_headers(&input, None, Some(&headers(&[("X-Trace", "ok")]))).unwrap();
    assert!(read_to_string(log.path()).unwrap().is_empty());
    prepare_headers(
        &input,
        None,
        Some(&headers(&[("Authorization", "injected")])),
    )
    .unwrap();
    drop(guard);
    let text = read_to_string(log.path()).unwrap();
    assert!(text.contains("dropping hook-injected 'Authorization' header for server 'My Server'"));
    assert!(text.contains("the existing credential is kept"));
    assert!(!text.contains("private"));
}

#[test]
fn explicit_prefixed_owner_does_not_require_a_name_only_exposure_match() {
    let registry = registry(server());
    let owners = ToolOwners {
        mapping: BTreeMap::from([("old-work".to_owned(), "alias".to_owned())]),
    };
    let policy = PrefixPolicy::default();
    let stdio = PayloadRules::default().stdio;
    let lookup = Lookup {
        registry: &registry,
        owners: &owners,
        policy: &policy,
        stdio: &stdio,
    };
    assert_eq!(
        resolve_server(&lookup, "old", "work")
            .unwrap()
            .fields
            .server_id,
        "one"
    );
    resolve_server(&lookup, "My_Server", "work").unwrap_err();
}

#[test]
fn missing_tool_has_no_http_override() {
    assert!(
        CallError::NotFound("absent".to_owned())
            .http_response()
            .unwrap()
            .is_none()
    );
}
