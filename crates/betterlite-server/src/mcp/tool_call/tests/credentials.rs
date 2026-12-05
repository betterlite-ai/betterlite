#![cfg(test)]

use super::super::credentials::{byok_header, stored_oauth_headers};
use super::super::error::CallError;
use super::{headers, server};
use crate::mcp::ops_auth::byok::{ByokChecks, ByokError, CredentialRead};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_db::mcp_user_credentials::types::CredentialError;
use betterlite_db::oauth_token_resolution::TokenResolutionError;
use betterlite_mcp::credential_contracts::byok_cache::{ByokCredentialCache, SystemClock};
use betterlite_mcp::oauth_resource::challenge::byok_www_authenticate;
use betterlite_mcp::server_record::MCPServer;
use futures_util::future::BoxFuture;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::time::Duration;

struct Store(Option<&'static str>);
impl CredentialRead for Store {
    async fn credential(
        &self,
        user: &str,
        server: &str,
    ) -> Result<Option<SecretString>, CredentialError> {
        assert_eq!((user, server), ("user", "one"));
        Ok(self.0.map(|value| SecretString::from(value.to_owned())))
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

#[tokio::test]
async fn byok_keeps_non_byok_and_loads_or_checks_credentials() {
    let mut record = server();
    let stored = Store(Some("stored"));
    let cache = cache();
    let checks = ByokChecks {
        database: Some(&stored),
        cache: &cache,
        proxy_base_url: "https://proxy.test",
        root_path: "/root",
    };
    let supplied = SecretString::from("supplied".to_owned());
    assert!(
        byok_header(&checks, &record, None, None)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        byok_header(&checks, &record, None, Some(&supplied))
            .await
            .unwrap()
            .unwrap()
            .expose_secret(),
        "supplied"
    );
    record.fields.is_byok = true;
    assert_eq!(
        byok_header(&checks, &record, Some("user"), None)
            .await
            .unwrap()
            .unwrap()
            .expose_secret(),
        "stored"
    );
    assert_eq!(
        byok_header(&checks, &record, Some("user"), Some(&supplied))
            .await
            .unwrap()
            .unwrap()
            .expose_secret(),
        "supplied"
    );
    assert!(matches!(
        byok_header(&checks, &record, None, Some(&supplied))
            .await
            .unwrap_err(),
        CallError::Byok(ByokError::Challenge { status: 401, .. })
    ));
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
    assert_eq!(detail.get("error").unwrap(), "byok_auth_required");
    assert_eq!(detail.get("server_id").unwrap(), "one");
    assert_eq!(detail.get("server_name").unwrap(), "Display");
    assert_eq!(
        detail.get("message").unwrap(),
        "No stored credential found for this BYOK server. Complete the OAuth authorization flow to provide your API key."
    );
    record.fields.server_name = None;
    let CallError::Byok(ByokError::Challenge {
        detail: fallback, ..
    }) = byok_header(&checks, &record, None, None).await.unwrap_err()
    else {
        panic!("expected fallback challenge");
    };
    assert_eq!(fallback.server_name, "My Server");
    let unavailable = ByokChecks::<Store> {
        database: None,
        cache: &cache,
        proxy_base_url: "https://proxy.test",
        root_path: "/root",
    };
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
    assert_eq!(
        result.get("Authorization").unwrap().expose_secret(),
        "Bearer stored"
    );
    let caller = headers(&[("Authorization", "Bearer caller")]);
    let forwarded = stored_oauth_headers(&token, &record, Some(&caller), Some(&principal))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        forwarded.get("Authorization").unwrap().expose_secret(),
        "Bearer caller"
    );
    assert!(
        stored_oauth_headers(&token, &record, None, None)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        stored_oauth_headers(&token, &record, None, Some(&auth(None)))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        stored_oauth_headers(&token, &record, None, Some(&auth(Some(""))))
            .await
            .unwrap()
            .is_none()
    );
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

fn failure<'call>(
    _record: &'call MCPServer,
    _user: &'call str,
) -> BoxFuture<'call, Result<Option<SecretString>, TokenResolutionError>> {
    Box::pin(async {
        Err(TokenResolutionError::Credential(
            CredentialError::MissingField { field: "token" },
        ))
    })
}

#[tokio::test]
async fn stored_oauth_failure_preserves_input() {
    let mut record = server();
    record.fields.auth_type = Some(MCPAuth::Oauth2);
    record.fields.delegate_auth_to_upstream = true;
    let principal = auth(Some("user"));
    assert!(
        stored_oauth_headers(&failure, &record, None, Some(&principal))
            .await
            .unwrap()
            .is_none()
    );
    let empty = headers(&[]);
    assert!(
        stored_oauth_headers(&failure, &record, Some(&empty), Some(&principal))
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
            .unwrap()
            .get("Authorization")
            .unwrap()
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
