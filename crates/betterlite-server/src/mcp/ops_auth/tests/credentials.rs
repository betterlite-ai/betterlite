#![cfg(test)]

use super::super::byok::{ByokChecks, ByokError, CredentialRead, Lookup};
use super::server;
use betterlite_db::mcp_user_credentials::types::CredentialError;
use betterlite_mcp::credential_contracts::byok_cache::{ByokCredentialCache, SystemClock};
use rstest::rstest;
use secrecy::{ExposeSecret, SecretString};
use std::collections::HashMap;
use std::future::{Future, Ready, ready};
use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

struct Store {
    value: Option<&'static str>,
    reads: AtomicUsize,
}
impl CredentialRead for Store {
    fn credential(
        &self,
        user: &str,
        server: &str,
    ) -> impl Future<Output = Result<Option<SecretString>, CredentialError>> + Send {
        assert_eq!((user, server), ("user", "one"));
        self.reads.fetch_add(1, Ordering::SeqCst);
        ready(Ok(self.value.map(SecretString::from)))
    }
}

#[rstest]
#[case::stored(Some("stored"))]
#[case::absent(None)]
#[case::empty(Some(""))]
#[tokio::test]
async fn byok_cache_and_challenge(#[case] value: Option<&'static str>) {
    let store = Store {
        value,
        reads: AtomicUsize::new(0),
    };
    let cache = ByokCredentialCache {
        max_size: 16,
        ttl: Duration::from_secs(60),
        clock: Box::new(SystemClock),
        entries: Mutex::new(HashMap::new()),
    };
    let checks = ByokChecks {
        database: Some(&store),
        cache: &cache,
        proxy_base_url: "https://proxy.example/",
        root_path: "/edge",
    };
    let target = server(r#""is_byok":true,"server_name":"Display""#);
    let Lookup::Credential(credential) = checks.lookup(&target, Some("user")).await.unwrap() else {
        panic!("expected a credential lookup result")
    };
    assert_eq!(credential.as_ref().map(ExposeSecret::expose_secret), value);
    let result = checks.check(&target, Some("user")).await;
    if value.is_some() {
        result.unwrap();
    } else {
        let ByokError::Challenge {
            status,
            detail,
            www_authenticate,
        } = result.unwrap_err()
        else {
            panic!("expected challenge")
        };
        assert_eq!(status, 401);
        assert_eq!(detail.error, "byok_auth_required");
        assert_eq!(detail.server_id, "one");
        assert_eq!(detail.server_name, "Display");
        assert_eq!(
            detail.message,
            "No stored credential found for this BYOK server. Complete the OAuth authorization flow to provide your API key."
        );
        assert_eq!(
            www_authenticate.as_deref(),
            Some(
                "Bearer resource_metadata=\"https://proxy.example/v1/mcp/oauth/protected-resource\""
            )
        );
    }
    assert_eq!(store.reads.load(Ordering::SeqCst), 1);
    assert!(cache.get_cached_byok_credential("other", "one").is_none());
}

#[rstest]
#[case::identity(
    None,
    401,
    "byok_auth_required",
    "User identity is required for BYOK servers"
)]
#[case::database(
    Some("user"),
    503,
    "byok_auth_unavailable",
    "BYOK credential check requires a database connection."
)]
#[tokio::test]
async fn byok_fails_closed(
    #[case] user: Option<&str>,
    #[case] status: u16,
    #[case] code: &str,
    #[case] message: &str,
) {
    let cache = ByokCredentialCache {
        max_size: 16,
        ttl: Duration::from_secs(60),
        clock: Box::new(SystemClock),
        entries: Mutex::new(HashMap::new()),
    };
    let checks = ByokChecks::<Store> {
        database: None,
        cache: &cache,
        proxy_base_url: "",
        root_path: "/edge",
    };
    let target = server(r#""is_byok":true""#);
    assert!(matches!(
        checks.lookup(&target, user).await.unwrap(),
        Lookup::IdentityMissing | Lookup::Unavailable
    ));
    let ByokError::Challenge {
        status: actual,
        detail,
        www_authenticate,
    } = checks.check(&target, user).await.unwrap_err()
    else {
        panic!("expected denial")
    };
    assert_eq!(actual, status);
    assert_eq!(detail.error, code);
    assert_eq!(detail.message, message);
    assert_eq!(detail.server_name, "One");
    assert_eq!(
        www_authenticate,
        (status == 401).then(|| {
            "Bearer resource_metadata=\"/edge/v1/mcp/oauth/protected-resource\"".to_owned()
        })
    );
    let ordinary = server(r#""is_byok":false""#);
    checks.check(&ordinary, user).await.unwrap();
    assert!(matches!(
        checks.lookup(&ordinary, user).await.unwrap(),
        Lookup::NotRequired
    ));
}

#[rstest]
#[case::oauth("oauth2", Some("token"), Some("Bearer token"))]
#[case::absent("oauth2", None, None)]
#[case::other("api_key", Some("token"), None)]
#[tokio::test]
async fn stored_oauth_header(
    #[case] mode: &str,
    #[case] token: Option<&str>,
    #[case] expected: Option<&str>,
) {
    use super::super::oauth::user_oauth_headers;
    let target = server(&format!(r#""auth_type":"{mode}""#));
    let result = user_oauth_headers(
        &target,
        Some(ready(token.map(|text| SecretString::from(text.to_owned())))),
    )
    .await;
    assert_eq!(
        result
            .as_ref()
            .and_then(|values| values.get("Authorization"))
            .map(ExposeSecret::expose_secret),
        expected
    );
    assert!(
        user_oauth_headers::<Ready<Option<SecretString>>>(&target, None)
            .await
            .is_none()
    );
}
