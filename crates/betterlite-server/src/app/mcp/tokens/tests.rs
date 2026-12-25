#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_db::oauth_token_resolution::UserTokenCaches as _;
use betterlite_mcp::credential_contracts::token_endpoint_auth::TokenEndpointAuthMethod;
use betterlite_mcp::oauth_identity_binding::proof::binding_proof;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::sso_assertions::assertion::SsoIdentityAssertion;
use betterlite_mcp::sso_assertions::read::SsoAssertionStore;
use betterlite_redis_fixture::server::RedisFixture;
use betterlite_server_mcp::mcp::outbound_credentials::dual_cache::AsyncCache as _;
use betterlite_server_mcp::mcp::outbound_credentials::per_user_oauth_store::chain::RedisChain as _;
use betterlite_server_mcp::mcp::outbound_credentials::per_user_oauth_store::lazy::RedisAvailability as _;
use betterlite_server_mcp::mcp::outbound_credentials::sso_assertion_refresher::client_config::SsoClientSource as _;
use betterlite_server_mcp::mcp::outbound_credentials::sso_assertion_refresher::store::CoordinatorFactory as _;
use betterlite_server_mcp::mcp::outbound_credentials::v2_store::{
    CredentialPayload, CredentialReader, CredentialValue,
};
use betterlite_server_mcp::mcp::outbound_credentials::{
    OAuthToken, OAuthTokenStore as _, TokenStoreUnavailable,
};
use chrono::{TimeDelta, Utc};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};

use super::per_user::{PerUserStore, ServerTokenCaches, lazy_store};
use super::redis::{UserKeyCache, token_codec};
use super::sso::SettingsSsoClient;
use crate::app::mcp::core::settings::McpSettings;
use crate::app::mcp::oauth_flows::cipher::tests::sealing;
use crate::app::mcp::state::McpState;
use crate::budget_services::tests::support::redis_cache;
use crate::routes::tests::{empty_config, state_for};

const LEGACY_KEY: &str = "mcp:per_user_token:user-1:server-1";
const BOUND_SERVER: &str = r#"{"server_id":"server-1","name":"server-1","transport":"http","auth_type":"oauth2","token_url":"https://idp.example.test/token","oauth_identity_binding":{"mode":"enforce","issuer":"https://idp.example.test","audiences":["mcp"],"caller_field":"user_id"}}"#;

// the credential row a fake table hands back on every read, stored under the given binding proof
struct StoredRow {
    proof: Option<String>,
    reads: AtomicUsize,
}

#[async_trait]
impl CredentialReader for StoredRow {
    async fn read_credential(
        &self,
        _user_id: &str,
        _server_id: &str,
    ) -> Result<Option<CredentialPayload>, TokenStoreUnavailable> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        Ok(Some(CredentialPayload {
            access_token: CredentialValue::Text("stored-bearer".to_owned()),
            refresh_token: CredentialValue::Null,
            expires_at: CredentialValue::Null,
            scopes: CredentialValue::Null,
            identity_binding_proof: self
                .proof
                .clone()
                .map_or(CredentialValue::Null, CredentialValue::Text),
        }))
    }
}

fn generic_client(variables: &[(&str, &str)]) -> SettingsSsoClient {
    let environment: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    SettingsSsoClient {
        settings: Arc::new(McpSettings::new(&empty_config(), &environment)),
    }
}

#[tokio::test]
async fn the_redis_chain_reads_the_auth_cache_on_every_build() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    assert!(mcp.tokens.redis.parts().is_none());
    assert!(!mcp.tokens.redis.is_available());
    assert!(mcp.tokens.redis.coordinator().is_none());
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let redis = redis_cache(&fixture).await;
    state
        .shared
        .auth_cache
        .attach_redis_cache(Some(redis), None);
    assert!(mcp.tokens.redis.parts().is_some());
    assert!(mcp.tokens.redis.is_available());
    assert!(mcp.tokens.redis.coordinator().is_some());
}

#[tokio::test]
async fn a_per_user_fetch_without_a_database_is_unavailable() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let error = mcp
        .tokens
        .per_user
        .fetch("user-1", "server-1")
        .await
        .unwrap_err();
    assert_eq!(error.detail, "Database not connected");
}

#[tokio::test]
async fn a_lazy_store_fetch_returns_the_stored_token() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let reader = Arc::new(StoredRow {
        proof: None,
        reads: AtomicUsize::new(0),
    });
    let store = lazy_store(
        &mcp.core,
        &mcp.identity,
        &state.shared,
        &mcp.tokens.redis,
        Arc::clone(&reader),
    );
    let token = store.fetch("user-1", "server-1").await.unwrap().unwrap();
    assert_eq!(token.access_token, "stored-bearer");
    assert_eq!(reader.reads.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_mismatched_binding_proof_drops_the_stored_token() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let server: MCPServer = serde_json::from_str(BOUND_SERVER).unwrap();
    let binding = server.fields.oauth_identity_binding.clone().unwrap();
    let settings = RegistrySettings {
        public_mcp_servers: Vec::new(),
        public_hub_strict: false,
        internal_ip_ranges: None,
    };
    *mcp.core.registry.servers.write().await =
        ServerRegistry::new(settings, vec![server], Vec::new());
    let stale = Arc::new(StoredRow {
        proof: Some("stale-proof".to_owned()),
        reads: AtomicUsize::new(0),
    });
    let dropped = lazy_store(
        &mcp.core,
        &mcp.identity,
        &state.shared,
        &mcp.tokens.redis,
        stale,
    );
    assert!(dropped.fetch("user-1", "server-1").await.unwrap().is_none());
    // a user_id caller field makes the principal the user id, so the current proof needs no user row
    let current = Arc::new(StoredRow {
        proof: Some(binding_proof(&binding, "user-1", "server-1", "user-1")),
        reads: AtomicUsize::new(0),
    });
    let kept = lazy_store(
        &mcp.core,
        &mcp.identity,
        &state.shared,
        &mcp.tokens.redis,
        current,
    );
    let token = kept.fetch("user-1", "server-1").await.unwrap().unwrap();
    assert_eq!(token.access_token, "stored-bearer");
}

#[tokio::test]
async fn invalidate_oauth_store_makes_the_next_fetch_read_the_reader_again() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let reader = Arc::new(StoredRow {
        proof: None,
        reads: AtomicUsize::new(0),
    });
    let store = Arc::new(lazy_store(
        &mcp.core,
        &mcp.identity,
        &state.shared,
        &mcp.tokens.redis,
        Arc::clone(&reader),
    ));
    let caches = ServerTokenCaches {
        lists: Arc::clone(&mcp.core.registry.lists),
        store: Arc::<PerUserStore<StoredRow>>::clone(&store),
        legacy: Arc::clone(&mcp.tokens.caches.legacy),
    };
    store.fetch("user-1", "server-1").await.unwrap().unwrap();
    store.fetch("user-1", "server-1").await.unwrap().unwrap();
    assert_eq!(reader.reads.load(Ordering::SeqCst), 1);
    caches
        .invalidate_oauth_store("user-1", "server-1")
        .await
        .unwrap();
    store.fetch("user-1", "server-1").await.unwrap().unwrap();
    assert_eq!(reader.reads.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn the_user_key_cache_keeps_a_text_blob_until_it_is_deleted() {
    let state = state_for(&empty_config());
    let cache = UserKeyCache {
        cache: Arc::clone(&state.shared.auth_cache),
    };
    cache
        .async_set_cache(LEGACY_KEY, "blob", Some(Duration::from_secs(60)))
        .await
        .unwrap();
    let stored = cache.async_get_cache(LEGACY_KEY).await.unwrap();
    assert!(
        matches!(&stored, Some(CacheValue::Text(blob)) if blob == "blob"),
        "{stored:?}"
    );
    cache.async_delete_cache(LEGACY_KEY).await.unwrap();
    assert!(cache.async_get_cache(LEGACY_KEY).await.unwrap().is_none());
}

#[tokio::test]
async fn delete_legacy_drops_the_user_api_key_cache_entry() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let cache = UserKeyCache {
        cache: Arc::clone(&state.shared.auth_cache),
    };
    cache
        .async_set_cache(LEGACY_KEY, "blob", None)
        .await
        .unwrap();
    mcp.tokens
        .caches
        .delete_legacy("user-1", "server-1")
        .await
        .unwrap();
    assert!(cache.async_get_cache(LEGACY_KEY).await.unwrap().is_none());
}

#[test]
fn the_token_codec_opens_its_own_blob_and_misses_on_garbage() {
    let codec = token_codec(&Arc::new(sealing(Some("salt"))));
    let token = OAuthToken {
        access_token: "bearer".to_owned(),
        expires_at: None,
        refresh_token: None,
        scopes: Vec::new(),
        identity_binding_proof: None,
    };
    let blob = codec.encode(&token).unwrap();
    assert!(!blob.contains("bearer"));
    let opened = codec.decode(&blob).unwrap();
    assert_eq!(opened.access_token, "bearer");
    assert!(codec.decode("not a sealed value").is_none());
}

#[test]
fn the_sso_client_is_none_when_one_generic_value_is_missing() {
    let source = generic_client(&[
        ("GENERIC_TOKEN_ENDPOINT", "https://idp.example.test/token"),
        ("GENERIC_CLIENT_ID", "gateway"),
    ]);
    assert!(source.client().is_none());
}

#[rstest]
#[case::true_in_capitals_posts_the_secret("TRUE", TokenEndpointAuthMethod::ClientSecretPost)]
#[case::any_other_text_sends_basic_auth("yes", TokenEndpointAuthMethod::ClientSecretBasic)]
fn the_sso_client_reads_generic_include_client_id(
    #[case] include: &str,
    #[case] method: TokenEndpointAuthMethod,
) {
    let source = generic_client(&[
        ("GENERIC_TOKEN_ENDPOINT", "https://idp.example.test/token"),
        ("GENERIC_CLIENT_ID", "gateway"),
        ("GENERIC_CLIENT_SECRET", "client-secret"),
        ("GENERIC_INCLUDE_CLIENT_ID", include),
    ]);
    let client = source.client().unwrap();
    assert_eq!(client.auth_method, method);
    assert_eq!(client.token_endpoint, "https://idp.example.test/token");
    assert_eq!(client.client_secret.expose_secret(), "client-secret");
}

#[tokio::test]
async fn the_assertion_store_passes_an_unexpired_assertion_through_untouched() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let assertion = SsoIdentityAssertion {
        id_token: SecretString::from("stored-id-token"),
        refresh_token: None,
        issuer: Some("https://idp.example.test".to_owned()),
        expires_at: Utc::now().checked_add_signed(TimeDelta::hours(1)),
    };
    let cache = &mcp.core.sso_assertions;
    cache.set_if_unchanged("user-1", &assertion, cache.epoch());
    let fetched = SsoAssertionStore::fetch(mcp.tokens.assertions.as_ref(), "user-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fetched.id_token.expose_secret(), "stored-id-token");
    assert_eq!(fetched.expires_at, assertion.expires_at);
}

#[tokio::test]
async fn an_expiring_assertion_without_a_refresh_token_reads_the_store_again() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let assertion = SsoIdentityAssertion {
        id_token: SecretString::from("stored-id-token"),
        refresh_token: None,
        issuer: None,
        expires_at: Utc::now().checked_add_signed(TimeDelta::seconds(30)),
    };
    let cache = &mcp.core.sso_assertions;
    cache.set_if_unchanged("user-1", &assertion, cache.epoch());
    // inside the 60 second skew the renewal judges the uncached row, which a store without a database never has
    let fetched = SsoAssertionStore::fetch(mcp.tokens.assertions.as_ref(), "user-1")
        .await
        .unwrap();
    assert!(fetched.is_none());
}
