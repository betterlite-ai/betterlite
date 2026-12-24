#![cfg(test)]

use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use betterlite_auth::auth_invalidation::transport::PubSubTransport;
use betterlite_auth::auth_pubsub::publish::PublishTasks;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::mcp::table_access::store::McpTableStore;
use betterlite_db::mcp_user_credentials::store::get_user_credential;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_mcp::byok_consent::store::AuthCodeStore;
use betterlite_mcp::credential_contracts::byok_cache::ByokCredentialCache;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces, StoredCipher};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;
use tower::ServiceExt as _;

use super::ByokCredentials;
use crate::app::mcp::core::credential_table::CredentialTable;
use crate::routes::mcp_byok_oauth::tests::{FORM_TYPE, FixedBaseUrl, VERIFIER, record};
use crate::routes::mcp_byok_oauth::{ByokOauthRoutes, routes};
use crate::routes::tests::{empty_config, state_for};
use crate::shared_ports::tests::support::dead_store;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn database() -> (PostgresFixture, Arc<PostgresStore>) {
    let url = Environment::parse_from(["byok-credentials"])
        .url
        .map(SecretString::from);
    let statements = pinned_schema::statements().await.unwrap();
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .unwrap();
    let manager = Manager::new(fixture.options.config.clone(), NoTls);
    let pool = Pool::builder(manager).max_size(1).build().unwrap();
    (fixture, Arc::new(PostgresStore { pool: Some(pool) }))
}

fn cipher() -> Arc<DbCipher> {
    Arc::new(StoredCipher {
        settings: CipherSettings {
            signing_key: Some(SecretString::from("byok-salt")),
            algorithm: Algorithm::XSalsa20Poly1305,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    })
}

// the cache every BYOK reader shares, holding a known-absent credential as a first tool call leaves it
fn absent_credential_cache() -> Arc<ByokCredentialCache> {
    let cache = Arc::clone(
        &state_for(&empty_config())
            .shared
            .mcp_registry
            .byok_credentials,
    );
    cache.cache_byok_credential("user-1", "srv-1", None);
    cache
}

fn credentials(
    db: &Arc<PostgresStore>,
    cipher: &Arc<DbCipher>,
    cache: &Arc<ByokCredentialCache>,
) -> ByokCredentials {
    ByokCredentials {
        table: Arc::new(CredentialTable {
            db: Arc::clone(db),
            availability: Arc::new(Availability::default()),
            publish: redis_config_change_publisher(None),
            cipher: Arc::clone(cipher),
        }),
        cache: Arc::clone(cache),
        transport: PubSubTransport {
            tasks: PublishTasks::default(),
            endpoint: None,
        },
    }
}

async fn redeem(sink: ByokCredentials) -> (StatusCode, String) {
    let codes = Arc::new(AuthCodeStore::new());
    codes.insert("code-1".to_owned(), record());
    let state = ByokOauthRoutes {
        codes,
        credentials: Some(sink),
        master_key: Some(SecretString::from("sk-master")),
        base_url: FixedBaseUrl("http://proxy.example.test".to_owned()),
        root_prefixes: Vec::new(),
    };
    let request = Request::builder()
        .method(Method::POST)
        .uri("/v1/mcp/oauth/token")
        .header(header::CONTENT_TYPE, FORM_TYPE)
        .body(Body::from(format!(
            "grant_type=authorization_code&code=code-1&code_verifier={VERIFIER}"
        )))
        .unwrap();
    let response = routes(Arc::new(state), "").oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test]
async fn a_stored_credential_drops_the_cached_one() {
    let (fixture, db) = database().await;
    let sealer = cipher();
    let cache = absent_credential_cache();
    let (status, body) = redeem(credentials(&db, &sealer, &cache)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        cache
            .get_cached_byok_credential("user-1", "srv-1")
            .is_none()
    );
    let availability = Availability::default();
    let client = PrismaClient {
        writer: &db,
        reader: &db,
        availability: &availability,
    };
    let rows = McpTableStore::new(Some(client), redis_config_change_publisher(None)).unwrap();
    let stored = get_user_credential(&rows, &sealer, "user-1", "srv-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.expose_secret(), "sk-user");
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn a_failed_store_keeps_the_cached_credential() {
    let db = Arc::new(dead_store());
    let cache = absent_credential_cache();
    let (status, body) = redeem(credentials(&db, &cipher(), &cache)).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body, r#"{"error":"server_error"}"#);
    let kept = cache.get_cached_byok_credential("user-1", "srv-1").unwrap();
    assert!(kept.credential.is_none());
}
