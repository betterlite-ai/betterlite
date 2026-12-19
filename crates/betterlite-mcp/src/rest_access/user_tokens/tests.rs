#![cfg(test)]
use super::token_server::TokenServerView;
use super::{
    UserTokenReads, is_v1_oauth2_server, prefetch_user_oauth_creds, user_oauth_extra_headers,
    v1_oauth2_server_ids,
};
use crate::rest_access::error::RestAccessError;
use crate::rest_access::tests::{registry, server};
use crate::server_record::{MCPServer, OAuth2Flow};
use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_db::mcp_user_credentials::types::{CredentialType, OAuthCredentialPayload};
use betterlite_db::oauth_token_resolution::ports::TokenServer;
use rstest::rstest;
use secrecy::SecretString;
use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, ready};
use std::sync::Mutex;
use tracing::instrument::WithSubscriber as _;
mod logs;

struct Fake {
    calls: Mutex<Vec<String>>,
    fault: Option<&'static str>,
    token: Option<&'static str>,
}
impl UserTokenReads for Fake {
    fn stored_credential(
        &self,
        user_id: &str,
        server_id: &str,
    ) -> impl Future<Output = Result<Option<OAuthCredentialPayload>, RestAccessError>> + Send {
        self.calls
            .lock()
            .unwrap()
            .push(format!("stored:{user_id}:{server_id}"));
        let result = match self.fault {
            Some("database") => Err(RestAccessError::Port(
                "Database not connected. Connect a database to use OAuth2 MCP tools.".to_owned(),
            )),
            Some("stored") => Err(RestAccessError::Port("test-store-failed".to_owned())),
            Some(_) | None => Ok(Some(payload(Some("test-stored")))),
        };
        ready(result)
    }
    fn user_credentials(
        &self,
        user_id: &str,
    ) -> impl Future<Output = Result<Vec<(String, OAuthCredentialPayload)>, RestAccessError>> + Send
    {
        self.calls.lock().unwrap().push(format!("list:{user_id}"));
        if self.fault == Some("list") {
            return ready(Err(RestAccessError::Port("test-list-failed".to_owned())));
        }
        ready(Ok(vec![
            ("test-id".to_owned(), payload(Some("test-one"))),
            ("test-other".to_owned(), payload(Some("test-two"))),
        ]))
    }
    fn valid_token(
        &self,
        user_id: &str,
        server: &MCPServer,
        credential: Option<OAuthCredentialPayload>,
    ) -> impl Future<Output = Result<Option<OAuthCredentialPayload>, RestAccessError>> + Send {
        let encoded = credential.map(|value| serde_json::to_string(&value).unwrap());
        self.calls.lock().unwrap().push(format!(
            "valid:{user_id}:{}:{encoded:?}",
            server.fields.server_id
        ));
        if self.fault == Some("valid") {
            return ready(Err(RestAccessError::Port(
                "test-resolver-failed".to_owned(),
            )));
        }
        if self.fault == Some("no-token") {
            return ready(Ok(Some(payload(None))));
        }
        ready(Ok(self.token.map(|token| payload(Some(token)))))
    }
}

fn payload(token: Option<&str>) -> OAuthCredentialPayload {
    OAuthCredentialPayload {
        access_token: token.map(|text| SecretString::from(text.to_owned())),
        credential_type: CredentialType::Oauth2,
        refresh_token: None,
        expires_at: None,
        connected_at: None,
        scopes: None,
        identity_binding_proof: None,
        server_id: None,
    }
}

#[rstest]
#[case::absent(None, false)]
#[case::v1(Some(server()), true)]
#[case::v2({let mut record = server(); record.fields.delegate_auth_to_upstream = false; Some(record)}, false)]
#[case::client({let mut record = server(); record.fields.oauth2_flow = Some(OAuth2Flow::ClientCredentials); Some(record)}, false)]
#[case::other({let mut record = server(); record.fields.auth_type = Some(MCPAuth::ApiKey); Some(record)}, false)]
#[case::no_auth({let mut record = server(); record.fields.auth_type = None; Some(record)}, false)]
fn classifies_resolver_ownership(#[case] record: Option<MCPServer>, #[case] expected: bool) {
    assert_eq!(is_v1_oauth2_server(record.as_ref()).unwrap(), expected);
}

#[test]
fn subset_skips_unknown_and_v2() {
    let mut v2 = server();
    v2.fields.server_id = "test-v2".to_owned();
    v2.fields.delegate_auth_to_upstream = false;
    let records = registry(vec![server(), v2]);
    let ids = ["test-id", "test-v2", "test-unknown", "test-id"].map(str::to_owned);
    assert_eq!(
        v1_oauth2_server_ids(&records, &ids).unwrap(),
        BTreeSet::from(["test-id".to_owned()])
    );
}

#[rstest]
#[case::absent(None)]
#[case::empty(Some(""))]
#[tokio::test]
async fn missing_user_never_reads(#[case] user: Option<&str>) {
    let port = Fake {
        calls: Mutex::new(Vec::new()),
        fault: None,
        token: Some("test-token"),
    };
    assert!(
        user_oauth_extra_headers(&port, &server(), user, None)
            .await
            .is_none()
    );
    assert!(prefetch_user_oauth_creds(&port, user).await.is_empty());
    assert!(port.calls.lock().unwrap().is_empty());
}

#[rstest]
#[case::v2({let mut record = server(); record.fields.delegate_auth_to_upstream = false; record})]
#[case::missing_id({let mut record = server(); record.fields.server_id.clear(); record})]
#[tokio::test]
async fn skipped_server_never_reads(#[case] record: MCPServer) {
    let port = Fake {
        calls: Mutex::new(Vec::new()),
        fault: None,
        token: Some("test-token"),
    };
    assert!(
        user_oauth_extra_headers(&port, &record, Some("test-user"), None)
            .await
            .is_none()
    );
    assert!(port.calls.lock().unwrap().is_empty());
}

#[rstest]
#[case::stored(None, Some("test-stored"), 2)]
#[case::prefetched(Some(BTreeMap::from([("test-id".to_owned(), payload(Some("test-prefetched")))])), Some("test-prefetched"), 1)]
#[case::missing_prefetch(Some(BTreeMap::new()), None, 1)]
#[tokio::test]
async fn resolves_even_prefetched_misses(
    #[case] prefetch: Option<BTreeMap<String, OAuthCredentialPayload>>,
    #[case] incoming: Option<&str>,
    #[case] calls: usize,
) {
    let port = Fake {
        calls: Mutex::new(Vec::new()),
        fault: None,
        token: Some("test-refreshed"),
    };
    assert_eq!(
        user_oauth_extra_headers(&port, &server(), Some("test-user"), prefetch.as_ref())
            .await
            .unwrap(),
        BTreeMap::from([(
            "Authorization".to_owned(),
            "Bearer test-refreshed".to_owned()
        )])
    );
    let recorded = port.calls.lock().unwrap();
    assert_eq!(recorded.len(), calls);
    let encoded = incoming.map(|value| serde_json::to_string(&payload(Some(value))).unwrap());
    assert_eq!(
        recorded.last().unwrap(),
        &format!("valid:test-user:test-id:{encoded:?}")
    );
    if prefetch.is_none() {
        assert_eq!(recorded.first().unwrap(), "stored:test-user:test-id");
    }
}

#[rstest]
#[case::missing(None, None)]
#[case::empty(Some(""), None)]
#[case::absent_token(None, Some("no-token"))]
#[tokio::test]
async fn unusable_tokens_are_omitted(
    #[case] token: Option<&'static str>,
    #[case] fault: Option<&'static str>,
) {
    let port = Fake {
        calls: Mutex::new(Vec::new()),
        fault,
        token,
    };
    assert!(
        user_oauth_extra_headers(&port, &server(), Some("test-user"), None)
            .await
            .is_none()
    );
}

#[rstest]
#[case::store("stored", "test-store-failed")]
#[case::database(
    "database",
    "Database not connected. Connect a database to use OAuth2 MCP tools."
)]
#[case::resolver("valid", "test-resolver-failed")]
#[tokio::test]
async fn warns_without_token(#[case] fault: &'static str, #[case] message: &str) {
    let port = Fake {
        calls: Mutex::new(Vec::new()),
        fault: Some(fault),
        token: Some("test-secret-token"),
    };
    let (buffer, subscriber) = logs::capture();
    assert!(
        user_oauth_extra_headers(&port, &server(), Some("test-user"), None)
            .with_subscriber(subscriber)
            .await
            .is_none()
    );
    let text = buffer.text();
    assert!(text.contains(&format!("_get_user_oauth_extra_headers: failed to retrieve credential for user=test-user server=test-id: {message}")));
    assert!(text.contains("WARN"));
    assert!(!text.contains("test-secret-token"));
    assert!(!text.contains("test-stored"));
}

#[tokio::test]
async fn prefetches_and_warns_on_failure() {
    let mut port = Fake {
        calls: Mutex::new(Vec::new()),
        fault: None,
        token: None,
    };
    let result = prefetch_user_oauth_creds(&port, Some("test-user")).await;
    assert_eq!(result.len(), 2);
    assert_eq!(
        serde_json::to_string(&result["test-id"]).unwrap(),
        serde_json::to_string(&payload(Some("test-one"))).unwrap()
    );
    assert_eq!(
        serde_json::to_string(&result["test-other"]).unwrap(),
        serde_json::to_string(&payload(Some("test-two"))).unwrap()
    );
    assert_eq!(*port.calls.lock().unwrap(), ["list:test-user"]);
    port.fault = Some("list");
    let (buffer, subscriber) = logs::capture();
    assert!(
        prefetch_user_oauth_creds(&port, Some("test-user"))
            .with_subscriber(subscriber)
            .await
            .is_empty()
    );
    assert!(buffer.text().contains(
        "_prefetch_user_oauth_creds: failed to prefetch for user=test-user: test-list-failed"
    ));
}

#[tokio::test]
async fn adapter_errors_propagate_or_warn() {
    let mut record = server();
    record.fields.delegate_auth_to_upstream = false;
    record.fields.upstream_token_header = Some("bad\nheader".to_owned());
    let error = is_v1_oauth2_server(Some(&record)).unwrap_err();
    assert!(matches!(error, RestAccessError::Port(_)));
    let records = registry(vec![record.clone()]);
    assert_eq!(
        v1_oauth2_server_ids(&records, &["test-id".to_owned()]).unwrap_err(),
        error
    );
    let port = Fake {
        calls: Mutex::new(Vec::new()),
        fault: None,
        token: None,
    };
    let (buffer, subscriber) = logs::capture();
    assert!(
        user_oauth_extra_headers(&port, &record, Some("test-user"), None)
            .with_subscriber(subscriber)
            .await
            .is_none()
    );
    assert!(buffer.text().contains("_get_user_oauth_extra_headers: failed to retrieve credential for user=test-user server=test-id:"));
    assert!(port.calls.lock().unwrap().is_empty());
}

#[rstest]
#[case::absent(None, false)]
#[case::disabled(Some("disabled"), false)]
#[case::audit(Some("audit"), false)]
#[case::enforce(Some("enforce"), true)]
fn token_server_binding_mode(#[case] mode: Option<&str>, #[case] expected: bool) {
    let mut record = server();
    record.fields.oauth_identity_binding = mode.map(|binding_mode| {
        serde_json::from_str(&format!(
            r#"{{"mode":"{binding_mode}","issuer":"https://test.example","audiences":["test-audience"]}}"#
        ))
        .unwrap()
    });
    assert_eq!(
        TokenServer::binding_enforced(&TokenServerView { server: &record }),
        expected
    );
    assert_eq!(
        TokenServer::server_id(&TokenServerView { server: &record }),
        "test-id"
    );
    assert_eq!(
        TokenServer::effective_token_url(&TokenServerView { server: &record }),
        None
    );
    record.fields.configured_token_url = Some("https://test.example/configured".to_owned());
    assert_eq!(
        TokenServer::effective_token_url(&TokenServerView { server: &record }),
        Some("https://test.example/configured")
    );
    record.fields.token_url = Some("https://test.example/discovered".to_owned());
    assert_eq!(
        TokenServer::effective_token_url(&TokenServerView { server: &record }),
        Some("https://test.example/discovered")
    );
}
