#![cfg(test)]

use super::super::credentials::{OAuthRead, byok_header, stored_oauth_headers};
use super::super::error::CallError;
use super::{headers, server};
use crate::mcp::ops_auth::byok::{ByokChecks, ByokError, CredentialRead};
use crate::mcp::upstream_client::Caller;
use crate::mcp::upstream_client::resolution::{identity, subject};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_db::mcp_user_credentials::types::CredentialError;
use betterlite_db::oauth_token_resolution::TokenResolutionError;
use betterlite_mcp::credential_contracts::byok_cache::{ByokCredentialCache, SystemClock};
use betterlite_mcp::oauth_resource::challenge::byok_www_authenticate;
use betterlite_mcp::server_record::MCPServer;
use futures_util::future::BoxFuture;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::{BTreeMap, HashMap};
use std::future::{Future, ready};
use std::sync::Mutex;
use std::time::Duration;

struct Store(Option<&'static str>);
impl CredentialRead for Store {
    fn credential(
        &self,
        user: &str,
        server: &str,
    ) -> impl Future<Output = Result<Option<SecretString>, CredentialError>> + Send {
        assert_eq!((user, server), ("user", "one"));
        ready(Ok(self.0.map(|value| SecretString::from(value.to_owned()))))
    }
}

fn cache() -> ByokCredentialCache {
    ByokCredentialCache {
        max_size: 4,
        ttl: Duration::from_secs(60),
        clock: Box::new(SystemClock),
        entries: Mutex::new(HashMap::new()),
    }
}

#[rstest]
#[case::ordinary_empty(false, None, None, None)]
#[case::ordinary_supplied(false, None, Some("supplied"), Some("supplied"))]
#[case::stored(true, Some("user"), None, Some("stored"))]
#[case::validated(true, Some("user"), Some("supplied"), Some("supplied"))]
#[tokio::test]
async fn byok_keeps_non_byok_and_loads_or_checks_credentials(
    #[case] byok: bool,
    #[case] user: Option<&str>,
    #[case] supplied: Option<&str>,
    #[case] expected: Option<&str>,
) {
    let mut record = server();
    record.fields.is_byok = byok;
    let stored = Store(Some("stored"));
    let cache = cache();
    let checks = ByokChecks {
        database: Some(&stored),
        cache: &cache,
        proxy_base_url: "https://proxy.test",
        root_path: "/root",
    };
    let header = supplied.map(SecretString::from);
    let actual = byok_header(&checks, &record, user, header.as_ref())
        .await
        .unwrap();
    assert_eq!(actual.as_ref().map(SecretString::expose_secret), expected);
}

#[tokio::test]
async fn missing_byok_returns_exact_detail_and_challenge() {
    let mut record = server();
    record.fields.is_byok = true;
    record.fields.server_name = Some("Display".to_owned());
    let empty = Store(None);
    let cache = cache();
    let checks = ByokChecks {
        database: Some(&empty),
        cache: &cache,
        proxy_base_url: "https://proxy.test",
        root_path: "/root",
    };
    let response = byok_header(&checks, &record, Some("user"), None)
        .await
        .unwrap_err()
        .http_response()
        .unwrap()
        .unwrap();
    assert_eq!(response.status, 401);
    assert_eq!(
        response.headers,
        [(
            "WWW-Authenticate".to_owned(),
            byok_www_authenticate("https://proxy.test", "/root")
        )]
    );
    let detail: BTreeMap<String, String> = serde_json::from_value(response.detail).unwrap();
    assert_eq!(detail["error"], "byok_auth_required");
    assert_eq!(detail["server_id"], "one");
    assert_eq!(detail["server_name"], "Display");
    assert_eq!(
        detail["message"],
        "No stored credential found for this BYOK server. Complete the OAuth authorization flow to provide your API key."
    );
}

#[rstest]
#[case::absent(None)]
#[case::supplied(Some("supplied"))]
#[tokio::test]
async fn byok_missing_identity_and_storage_return_challenges(#[case] header: Option<&str>) {
    let mut record = server();
    record.fields.is_byok = true;
    let cache = cache();
    let unavailable = ByokChecks::<Store> {
        database: None,
        cache: &cache,
        proxy_base_url: "https://proxy.test",
        root_path: "/root",
    };
    let supplied = header.map(SecretString::from);
    let CallError::Byok(ByokError::Challenge {
        detail: fallback, ..
    }) = byok_header(&unavailable, &record, None, supplied.as_ref())
        .await
        .unwrap_err()
    else {
        panic!("expected fallback challenge");
    };
    assert_eq!(fallback.server_name, "My Server");
    assert!(matches!(
        byok_header(&unavailable, &record, Some("new-user"), None)
            .await
            .unwrap_err(),
        CallError::Byok(ByokError::Challenge { status: 401, .. })
    ));
}

pub(super) fn auth(user: Option<&str>) -> UserAPIKeyAuth {
    let fields = user
        .map(|id| BTreeMap::from([("user_id".to_owned(), JsonData::String(id.to_owned()))]))
        .unwrap_or_default();
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

fn token<'call>(
    record: &'call MCPServer,
    user: &'call str,
) -> BoxFuture<'call, Result<Option<SecretString>, TokenResolutionError>> {
    Box::pin(async move {
        assert_eq!(record.fields.server_id, "one");
        assert_eq!(user, "user");
        Ok(Some(SecretString::from("stored".to_owned())))
    })
}

#[tokio::test]
async fn stored_oauth_only_fills_legacy_user_oauth_without_client_headers() {
    let mut record = server();
    record.fields.auth_type = Some(MCPAuth::Oauth2);
    record.fields.delegate_auth_to_upstream = true;
    let principal = auth(Some("user"));
    let result = stored_oauth_headers(&token, &record, None, Some(&principal))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result["Authorization"].expose_secret(), "Bearer stored");
    let caller = headers(&[("Authorization", "Bearer caller")]);
    let forwarded = stored_oauth_headers(&token, &record, Some(&caller), Some(&principal))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(forwarded["Authorization"].expose_secret(), "Bearer caller");
    record.fields.auth_type = None;
    assert!(
        stored_oauth_headers(&token, &record, None, Some(&principal))
            .await
            .unwrap()
            .is_none()
    );
    record.fields.auth_type = Some(MCPAuth::Oauth2);
    record.fields.delegate_auth_to_upstream = false;
    record.fields.client_id = Some("client".to_owned());
    record.fields.client_secret = Some(serde_json::from_str("\"secret\"").unwrap());
    record.fields.token_url = Some("https://idp.test/token".to_owned());
    assert!(
        stored_oauth_headers(&token, &record, None, Some(&principal))
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn stored_oauth_failure_preserves_input() {
    let failure: &OAuthRead = &|_record, _user| {
        Box::pin(async {
            Err(TokenResolutionError::Credential(
                CredentialError::MissingField { field: "token" },
            ))
        })
    };
    let mut record = server();
    record.fields.auth_type = Some(MCPAuth::Oauth2);
    record.fields.delegate_auth_to_upstream = true;
    let principal = auth(Some("user"));
    assert!(
        stored_oauth_headers(failure, &record, None, Some(&principal))
            .await
            .unwrap()
            .is_none()
    );
    let empty = headers(&[]);
    assert!(
        stored_oauth_headers(failure, &record, Some(&empty), Some(&principal))
            .await
            .unwrap()
            .unwrap()
            .is_empty()
    );
}

fn never_read<'call>(
    _record: &'call MCPServer,
    _user: &'call str,
) -> BoxFuture<'call, Result<Option<SecretString>, TokenResolutionError>> {
    Box::pin(async { panic!("stored OAuth must not be read") })
}

#[tokio::test]
async fn stored_oauth_skips_ineligible_servers_without_reading() {
    let principal = auth(Some("user"));
    let mut record = server();
    assert!(
        stored_oauth_headers(&never_read, &record, None, Some(&principal))
            .await
            .unwrap()
            .is_none()
    );
    record.fields.auth_type = Some(MCPAuth::Oauth2);
    record.fields.delegate_auth_to_upstream = true;
    assert!(
        stored_oauth_headers(&never_read, &record, None, None)
            .await
            .unwrap()
            .is_none()
    );
    let caller = headers(&[("Authorization", "Bearer caller")]);
    assert_eq!(
        stored_oauth_headers(&never_read, &record, Some(&caller), Some(&principal))
            .await
            .unwrap()
            .unwrap()["Authorization"]
            .expose_secret(),
        "Bearer caller"
    );
    record.fields.delegate_auth_to_upstream = false;
    assert!(
        stored_oauth_headers(&never_read, &record, None, Some(&principal))
            .await
            .unwrap()
            .is_none()
    );
}

#[rstest]
#[case::anonymous(None)]
#[case::missing_user(Some(auth(None)))]
#[case::empty_user(Some(auth(Some(""))))]
#[tokio::test]
async fn stored_oauth_requires_nonempty_user(#[case] principal: Option<UserAPIKeyAuth>) {
    let mut record = server();
    record.fields.auth_type = Some(MCPAuth::Oauth2);
    record.fields.delegate_auth_to_upstream = true;
    assert!(
        stored_oauth_headers(&never_read, &record, None, principal.as_ref())
            .await
            .unwrap()
            .is_none()
    );
}

#[test]
fn shared_identity_preserves_user_team_org_and_subject_token() {
    let principal = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::from([
        ("user_id".to_owned(), JsonData::String("user".to_owned())),
        ("team_id".to_owned(), JsonData::String("team".to_owned())),
        ("org_id".to_owned(), JsonData::String("org".to_owned())),
    ])))
    .unwrap();
    let projected = identity(Some(&principal)).unwrap();
    assert_eq!(projected.user.as_deref(), Some("user"));
    assert_eq!(projected.team.as_deref(), Some("team"));
    assert_eq!(projected.org.as_deref(), Some("org"));
    let token = SecretString::from("subject-token");
    let caller = Caller {
        auth: Some(&principal),
        raw_headers: &[],
        client_ip: None,
        root_path: "",
    };
    let resolved = subject(&caller, Some(&token)).unwrap();
    assert_eq!(resolved.subject_id, "user");
    assert_eq!(resolved.tenant_id, "org");
    assert_eq!(
        resolved.inbound_token.unwrap().expose_secret(),
        "subject-token"
    );
    let anonymous = identity(None).unwrap();
    assert!(anonymous.user.is_none());
    assert!(anonymous.team.is_none());
    assert!(anonymous.org.is_none());
}
