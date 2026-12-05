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
        prepare_headers(&input, None, None)
            .unwrap()
            .get("X-Trace")
            .unwrap()
            .expose_secret(),
        "inbound"
    );
    let built = prepare_headers(&input, Some(&static_values), Some(&hook)).unwrap();
    assert_eq!(built.get("X-Trace").unwrap().expose_secret(), "hook");
    assert_eq!(built.get("X-Static").unwrap().expose_secret(), "kept");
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
        prepare_headers(&api_key, None, Some(&hook))
            .unwrap()
            .get("authorization")
            .unwrap()
            .expose_secret(),
        "untrusted"
    );
}

#[test]
fn resolves_owned_tool_and_refuses_name_only_unknown() {
    let registry = ServerRegistry::new(
        RegistrySettings {
            public_mcp_servers: Vec::new(),
            public_hub_strict: false,
            internal_ip_ranges: None,
        },
        vec![server()],
        Vec::new(),
    );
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
    assert_eq!(
        resolve_server(&lookup, "alias", "work")
            .unwrap()
            .fields
            .server_id,
        "one"
    );
    assert_eq!(
        resolve_server(&lookup, "My_Server", "work")
            .unwrap()
            .fields
            .server_id,
        "one"
    );
    assert_eq!(
        resolve_server(&lookup, "alias", "unknown")
            .unwrap_err()
            .to_string(),
        "Tool unknown not found"
    );
    assert_eq!(
        resolve_server(&lookup, "missing", "work")
            .unwrap_err()
            .to_string(),
        "Tool work not found"
    );
}

#[tokio::test]
async fn limits_reuse_resize_disable_and_release() {
    let limits = CallLimits::default();
    let first = limits.semaphore("one", Some(1)).unwrap().unwrap();
    let same = limits.semaphore("one", Some(1)).unwrap().unwrap();
    assert!(Arc::ptr_eq(&first, &same));
    let held = Arc::clone(&first).acquire_owned().await.unwrap();
    assert!(same.try_acquire().is_err());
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
#[case::ordinary(None, (false, false, false))]
#[case::oauth(Some(MCPAuth::Oauth2), (false, true, true))]
#[case::migrated(Some(MCPAuth::Oauth2), (false, false, true))]
#[case::m2m(Some(MCPAuth::Oauth2), (true, false, false))]
#[case::forwarded(Some(MCPAuth::TruePassthrough), (false, false, true))]
#[case::delegated(Some(MCPAuth::OauthDelegate), (false, false, true))]
#[case::obo(Some(MCPAuth::Oauth2TokenExchange), (false, false, false))]
#[case::jag(Some(MCPAuth::Oauth2IdJag), (false, false, false))]
fn header_auth_modes(#[case] auth_type: Option<MCPAuth>, #[case] choices: (bool, bool, bool)) {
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
    assert!(!built.contains_key("Authorization"));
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
    assert_eq!(
        values.get("Authorization").unwrap().expose_secret(),
        "upstream"
    );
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
        server: &record,
        credential: Some(&empty),
        oauth: None,
        raw: &[],
        auth: None,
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
    let registry = ServerRegistry::new(
        RegistrySettings {
            public_mcp_servers: Vec::new(),
            public_hub_strict: false,
            internal_ip_ranges: None,
        },
        vec![record],
        Vec::new(),
    );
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
    assert_eq!(
        resolve_server(&lookup, "", "work")
            .unwrap()
            .fields
            .server_id,
        "one"
    );
    assert_eq!(
        resolve_server(&lookup, "alias", "work")
            .unwrap()
            .fields
            .server_id,
        "one"
    );
    assert!(resolve_server(&lookup, "other", "work").is_err());
    assert!(resolve_server(&lookup, "alias", "absent").is_err());
    assert!(
        CallError::NotFound("absent".to_owned())
            .http_response()
            .unwrap()
            .is_none()
    );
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
    assert!(
        limits
            .semaphore("max", Some(maximum.checked_add(1).unwrap()))
            .is_err()
    );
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
    assert_eq!(
        outgoing.get("Authorization").unwrap().expose_secret(),
        "Bearer upstream"
    );
    assert_eq!(outgoing.get("X-OAuth").unwrap().expose_secret(), "kept");
    assert!(!outgoing.contains_key("X-Trace"));
    assert!(
        prepare_headers(
            &HeaderInput {
                server: &record,
                credential: None,
                oauth: None,
                raw: &[],
                auth: None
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
    let registry = ServerRegistry::new(
        RegistrySettings {
            public_mcp_servers: Vec::new(),
            public_hub_strict: false,
            internal_ip_ranges: None,
        },
        vec![server()],
        Vec::new(),
    );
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
    assert!(resolve_server(&lookup, "My_Server", "work").is_err());
}
