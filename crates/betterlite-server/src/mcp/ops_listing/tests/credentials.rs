#![cfg(test)]
#[path = "fixtures/rows.rs"]
mod rows;
use self::rows::Rows;
use super::server;
use crate::mcp::ops_auth::byok::{ByokChecks, DatabaseRead};
use crate::mcp::ops_auth::{PreparedHeaders, ServerAuth};
use crate::mcp::ops_listing::credentials::{Credentials as _, StoredCredentials};
use crate::mcp::upstream_auth::Headers;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_db::mcp_user_credentials::store::store_user_credential;
use betterlite_db::oauth_token_resolution::ports::PrefetchedCredentials;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_mcp::credential_contracts::byok_cache::{ByokCredentialCache, SystemClock};
use betterlite_mcp::server_record::{MCPServer, OAuth2Flow};
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces};
use rstest::rstest;
use secrecy::{ExposeSecret, SecretString};
use std::collections::HashMap;
use std::future::{Ready, ready};
use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

struct Store {
    rows: Rows,
    cipher: DbCipher,
    cache: ByokCredentialCache,
}
impl Default for Store {
    fn default() -> Self {
        Self {
            rows: Rows(Mutex::new(None), AtomicUsize::new(0)),
            cipher: DbCipher {
                settings: CipherSettings {
                    signing_key: Some(SecretString::from("salt")),
                    algorithm: Algorithm::XSalsa20Poly1305,
                },
                nonces: OsNonces,
                diagnostics: TracingDiagnostics,
            },
            cache: ByokCredentialCache {
                max_size: 16,
                ttl: Duration::from_secs(60),
                clock: Box::new(SystemClock),
                entries: Mutex::new(HashMap::new()),
            },
        }
    }
}
#[derive(Clone, Copy)]
enum Mode {
    User,
    Client,
    Anonymous,
    V2,
    NonOauth,
}
fn principal() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(
        serde_json::from_str(r#"{"user_id":"user"}"#).unwrap(),
    ))
    .unwrap()
}
fn forwarded(extra: Option<&str>) -> PreparedHeaders {
    PreparedHeaders {
        auth: None,
        extra: extra
            .map(|text| Headers::from([("Authorization".to_owned(), SecretString::from(text))])),
    }
}
fn token_auth(text: Option<&str>) -> PreparedHeaders {
    PreparedHeaders {
        auth: text.map(|value| ServerAuth::Token(SecretString::from(value))),
        extra: None,
    }
}
fn header_value(headers: &PreparedHeaders) -> Option<&str> {
    headers
        .extra
        .as_ref()
        .and_then(|values| values.get("Authorization"))
        .map(ExposeSecret::expose_secret)
}
fn oauth_record(mode: Mode) -> MCPServer {
    let mut record = server();
    record.fields.auth_type = Some(MCPAuth::Oauth2);
    record.fields.is_byok = true;
    match mode {
        Mode::User | Mode::Anonymous => {}
        Mode::Client => record.fields.oauth2_flow = Some(OAuth2Flow::ClientCredentials),
        Mode::V2 => record.fields.is_byok = false,
        Mode::NonOauth => {
            record.fields.auth_type = None;
            record.fields.is_byok = false;
        }
    }
    record
}
fn stored_credentials<'store, Resolve>(
    store: &'store Store,
    database: &'store DatabaseRead<'store, Rows>,
    resolve: Resolve,
) -> StoredCredentials<'store, Rows, DatabaseRead<'store, Rows>, Resolve>
where
    Resolve: Fn(MCPServer, Option<UserAPIKeyAuth>, PrefetchedCredentials) -> Ready<Option<SecretString>>
        + Sync,
{
    StoredCredentials {
        rows: Some(&store.rows),
        cipher: &store.cipher,
        byok: ByokChecks {
            database: Some(database),
            cache: &store.cache,
            proxy_base_url: "",
            root_path: "",
        },
        resolve,
    }
}
#[rstest]
#[case::stored_wins(
    Mode::User,
    Some("forwarded"),
    Some("stored"),
    true,
    Some("Bearer stored")
)]
#[case::stored_missing(Mode::User, Some("forwarded"), None, true, Some("forwarded"))]
#[case::client_forwarded(
    Mode::Client,
    Some("forwarded"),
    Some("stored"),
    false,
    Some("forwarded")
)]
#[case::client_fallback(Mode::Client, None, Some("stored"), true, Some("Bearer stored"))]
#[case::anonymous_forwarded(
    Mode::Anonymous,
    Some("forwarded"),
    Some("stored"),
    false,
    Some("forwarded")
)]
#[case::anonymous_fallback(Mode::Anonymous, None, Some("stored"), false, None)]
#[case::v2_skips_legacy(Mode::V2, None, Some("stored"), false, None)]
#[case::non_oauth(Mode::NonOauth, None, Some("stored"), false, None)]
#[tokio::test]
async fn oauth_precedence(
    #[case] mode: Mode,
    #[case] extra: Option<&str>,
    #[case] token: Option<&str>,
    #[case] called: bool,
    #[case] expected: Option<&str>,
) {
    let store = Store::default();
    let database = DatabaseRead {
        rows: &store.rows,
        cipher: &store.cipher,
    };
    let calls = Mutex::new(Vec::new());
    let credentials = stored_credentials(&store, &database, |requested, principal, prefetched| {
        calls
            .lock()
            .unwrap()
            .push((requested, principal, prefetched));
        ready(token.map(SecretString::from))
    });
    let auth = principal();
    let record = oauth_record(mode);
    let caller = (!matches!(mode, Mode::Anonymous)).then_some(&auth);
    let mut headers = forwarded(extra);
    credentials
        .resolve(&record, caller, &PrefetchedCredentials::new(), &mut headers)
        .await
        .unwrap();
    assert_eq!(calls.lock().unwrap().len(), usize::from(called));
    assert_eq!(header_value(&headers), expected);
    if called {
        let (seen_server, seen_auth) = {
            let seen = calls.lock().unwrap();
            let (stored_server, stored_auth, _) = seen.first().unwrap();
            (
                stored_server.fields.server_id.clone(),
                stored_auth.is_some(),
            )
        };
        assert_eq!(seen_server, "internal");
        assert_eq!(seen_auth, caller.is_some());
    }
}
#[rstest]
#[case::oauth(Some(MCPAuth::Oauth2), 1)]
#[case::other(Some(MCPAuth::ApiKey), 0)]
#[case::none(None, 0)]
#[tokio::test]
async fn prefetch_only_for_oauth(#[case] auth_type: Option<MCPAuth>, #[case] count: usize) {
    let store = Store::default();
    store_user_credential(
        &store.rows,
        &store.cipher,
        "user",
        "one",
        r#"{"type":"oauth2","access_token":"stored"}"#,
    )
    .await
    .unwrap();
    let database = DatabaseRead {
        rows: &store.rows,
        cipher: &store.cipher,
    };
    let credentials = stored_credentials(&store, &database, |_, _, _| ready(None));
    let auth = principal();
    let mut record = server();
    record.fields.auth_type = auth_type;
    let found = credentials.prefetch(&[record], Some(&auth)).await;
    assert_eq!(store.rows.1.load(Ordering::SeqCst), count);
    assert_eq!(found.len(), count);
    if count == 1 {
        assert_eq!(
            found["one"].access_token.as_ref().unwrap().expose_secret(),
            "stored"
        );
    }
}
#[rstest]
#[case::stored(None, Some("stored"), Some("stored"))]
#[case::explicit(Some("explicit"), Some("stored"), Some("explicit"))]
#[case::missing(None, None, None)]
#[tokio::test]
async fn byok_precedence(
    #[case] explicit: Option<&str>,
    #[case] credential: Option<&str>,
    #[case] expected: Option<&str>,
) {
    let store = Store::default();
    if let Some(text) = credential {
        store_user_credential(&store.rows, &store.cipher, "user", "internal", text)
            .await
            .unwrap();
    }
    let database = DatabaseRead {
        rows: &store.rows,
        cipher: &store.cipher,
    };
    let credentials = stored_credentials(&store, &database, |_, _, _| ready(None));
    let mut record = server();
    record.fields.is_byok = true;
    let auth = principal();
    let mut headers = token_auth(explicit);
    credentials
        .resolve(
            &record,
            Some(&auth),
            &PrefetchedCredentials::new(),
            &mut headers,
        )
        .await
        .unwrap();
    match headers.auth {
        Some(ServerAuth::Token(token)) => assert_eq!(Some(token.expose_secret()), expected),
        None => assert_eq!(expected, None),
        Some(ServerAuth::Headers(_)) => panic!("expected token"),
    }
    let cached = store.cache.entries.lock().unwrap();
    assert_eq!(cached.len(), usize::from(explicit.is_none()));
}
