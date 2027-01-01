#![cfg(test)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::oauth_token_resolution::UserTokenCaches as _;
use betterlite_mcp::oauth_identity_binding::proof::binding_proof;
use betterlite_mcp::outbound_credentials::collaborators::{
    OAuthTokenStore as _, TokenStoreUnavailable as ResolverUnavailable,
};
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
use betterlite_mcp::server_record::{MCPOAuthIdentityBinding, MCPServer};
use betterlite_models::decisions::Json;
use betterlite_server_mcp::mcp::oauth_caches::per_user::PerUserToken;
use betterlite_server_mcp::mcp::outbound_credentials::TokenStoreUnavailable;
use betterlite_server_mcp::mcp::outbound_credentials::authz_code_refresher::ports::{
    CredentialPersist as _, PersistRequest,
};
use betterlite_server_mcp::mcp::outbound_credentials::v2_store::{
    CredentialPayload, CredentialReader, CredentialValue,
};
use betterlite_server_mcp::mcp::server_writes::TokenCacheInvalidation as _;
use betterlite_server_mcp::mcp::upstream_discovery::DiscoveryError;
use betterlite_server_mcp::mcp::upstream_discovery::key::DiscoveryKey;
use futures_util::FutureExt as _;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::JoinSet;

use super::build;
use crate::app::mcp::state::McpState;
use crate::app::mcp::tokens::redis::tests::fake_cache;
use crate::routes::tests::{empty_config, state_for, state_over};
use crate::shared_ports::tests::support::AgentDatabase;

#[derive(Default)]
struct Reader {
    reads: AtomicUsize,
    proof: Option<String>,
}

#[async_trait]
impl CredentialReader for Reader {
    async fn read_credential(
        &self,
        user_id: &str,
        server_id: &str,
    ) -> Result<Option<CredentialPayload>, TokenStoreUnavailable> {
        let index = self.reads.fetch_add(1, Ordering::SeqCst);
        let identity_binding_proof = self
            .proof
            .clone()
            .map_or(CredentialValue::Null, CredentialValue::Text);
        Ok(Some(CredentialPayload {
            access_token: CredentialValue::Text(format!("{user_id}-{server_id}-{index}")),
            scopes: CredentialValue::Array(vec![CredentialValue::Text("read".to_owned())]),
            expires_at: CredentialValue::Text("2099-01-01".to_owned()),
            refresh_token: CredentialValue::Null,
            identity_binding_proof,
        }))
    }
}

async fn install(mcp: &McpState, issuer: &str) -> String {
    let mut server: MCPServer =
        serde_json::from_str(r#"{"server_id":"docs","name":"Server","transport":"http"}"#).unwrap();
    let mut binding: MCPOAuthIdentityBinding = serde_json::from_str(
        r#"{"issuer":"issuer","mode":"enforce","audiences":["docs"],"caller_field":"user_id"}"#,
    )
    .unwrap();
    issuer.clone_into(&mut binding.issuer);
    let proof = binding_proof(&binding, "amy", "docs", "amy");
    server.fields.oauth_identity_binding = Some(binding);
    let settings = RegistrySettings {
        public_mcp_servers: Vec::new(),
        public_hub_strict: false,
        internal_ip_ranges: None,
    };
    *mcp.core.registry.servers.write().await =
        ServerRegistry::new(settings, vec![server], Vec::new());
    proof
}

#[tokio::test]
async fn invalidation_reloads_only_the_named_grant() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let reader = Arc::new(Reader::default());
    let caches = build(
        &mcp.core,
        &mcp.tokens.binding,
        &mcp.tokens.credentials,
        &mcp.tokens.assertions.factory,
        Arc::clone(&reader),
    );
    let first = caches.oauth.fetch("amy", "docs").await.unwrap().unwrap();
    assert_eq!(first.access_token.expose_secret(), "amy-docs-0");
    assert_eq!(first.scopes, ["read"]);
    assert_eq!(first.expires_at.unwrap().timestamp(), 4_070_908_800);
    caches.invalidate_oauth_store("ben", "docs").await.unwrap();
    let unchanged = caches.oauth.fetch("amy", "docs").await.unwrap().unwrap();
    assert_eq!(unchanged.access_token.expose_secret(), "amy-docs-0");
    caches.invalidate_oauth_store("amy", "docs").await.unwrap();
    let reloaded = caches.oauth.fetch("amy", "docs").await.unwrap().unwrap();
    assert_eq!(reloaded.access_token.expose_secret(), "amy-docs-1");
    assert_eq!(reader.reads.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn binding_changes_evict_cached_and_reject_stored_tokens() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let proof = install(&mcp, "https://old").await;
    let reader = Arc::new(Reader {
        reads: AtomicUsize::new(0),
        proof: Some(proof),
    });
    let caches = build(
        &mcp.core,
        &mcp.tokens.binding,
        &mcp.tokens.credentials,
        &mcp.tokens.assertions.factory,
        Arc::clone(&reader),
    );
    assert!(caches.oauth.fetch("amy", "docs").await.unwrap().is_some());
    assert!(caches.oauth.fetch("ben", "docs").await.unwrap().is_none());
    drop(install(&mcp, "https://new").await);
    assert!(caches.oauth.fetch("amy", "docs").await.unwrap().is_none());
    assert_eq!(reader.reads.load(Ordering::SeqCst), 2);
    assert!(caches.oauth.fetch("amy", "docs").await.unwrap().is_none());
    assert_eq!(reader.reads.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn a_registry_write_cannot_bypass_binding() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let proof = install(&mcp, "https://issuer").await;
    let caches = build(
        &mcp.core,
        &mcp.tokens.binding,
        &mcp.tokens.credentials,
        &mcp.tokens.assertions.factory,
        Arc::new(Reader::default()),
    );
    let writer = mcp.core.registry.servers.write().await;
    let mut fetch = caches.oauth.fetch("amy", "docs");
    assert!(fetch.as_mut().now_or_never().is_none());
    drop(writer);
    assert!(fetch.await.unwrap().is_none());
    let matching = build(
        &mcp.core,
        &mcp.tokens.binding,
        &mcp.tokens.credentials,
        &mcp.tokens.assertions.factory,
        Arc::new(Reader {
            reads: AtomicUsize::new(0),
            proof: Some(proof),
        }),
    );
    let next_write = mcp.core.registry.servers.write().await;
    let mut valid = matching.oauth.fetch("amy", "docs");
    assert!(valid.as_mut().now_or_never().is_none());
    drop(next_write);
    assert!(valid.await.unwrap().is_some());
}

#[tokio::test]
async fn discovery_invalidation_is_scoped_to_the_server() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let cache = &mcp.core.registry.lists.prompts;
    let key = DiscoveryKey("docs".to_owned(), Some("user".to_owned()));
    cache
        .get(key.clone(), async { Ok(Vec::new()) })
        .await
        .unwrap();
    mcp.tokens.caches.invalidate_discovery_lists("other");
    cache
        .get(key.clone(), async { Err(DiscoveryError::InvalidEntry) })
        .await
        .unwrap();
    mcp.tokens.caches.invalidate("amy", "docs").await.unwrap();
    let error = cache
        .get(key, async { Err(DiscoveryError::InvalidEntry) })
        .await
        .unwrap_err();
    assert!(matches!(error.as_ref(), DiscoveryError::InvalidEntry));
}

#[tokio::test]
async fn redis_attached_after_first_read_supplies_the_resolver() {
    let mut config = empty_config();
    config.general_settings.cipher.signing_key = Some(SecretString::from("cache-salt"));
    let state = state_for(&config);
    let mcp = McpState::shared(&state);
    let store = &mcp.tokens.resolver.collaborators.oauth_token_store;
    assert_eq!(
        store.fetch("amy", "docs").await.err(),
        Some(ResolverUnavailable)
    );
    let mut tasks = JoinSet::new();
    let (backend, history) = fake_cache(&mut tasks).await;
    let redis = Arc::new(backend);
    *state.shared.cache_reinit.usage.lock().unwrap() = Some(Arc::clone(&redis));
    state.shared.cache.attach_redis_cache(Some(redis), None);
    let grant = PerUserToken {
        access_token: "secret-bearer",
        ttl_seconds: 300,
        identity_binding_proof: None,
    };
    let caches = &mcp.tokens.caches;
    caches.legacy.set("amy", "docs", grant).await;
    let key = "mcp:per_user_token:amy:docs";
    let Some(Json::Text(blob)) = state.shared.cache.get_cache(key, true) else {
        panic!("missing encrypted credential");
    };
    assert!(!blob.contains("secret-bearer"));
    let codec = mcp.tokens.assertions.factory.codec();
    assert!(codec.decode("bad").is_none());
    let token = store.fetch("amy", "docs").await.unwrap().unwrap();
    assert_eq!(token.access_token.expose_secret(), "secret-bearer");
    caches.delete_legacy("amy", "docs").await.unwrap();
    assert!(state.shared.cache.get_cache(key, true).is_none());
    assert!(history.lock().unwrap().iter().any(|args| args[0] == "DEL"));
    assert_eq!(
        store.fetch("amy", "docs").await.err(),
        Some(ResolverUnavailable)
    );
    assert!(history.lock().unwrap().iter().any(|args| args[0] == "GET"));
}

#[tokio::test]
async fn postgres_round_trips_the_refreshed_grant() {
    let db = AgentDatabase::start().await;
    let mut config = empty_config();
    config.general_settings.cipher.signing_key = Some(SecretString::from("test-key"));
    let stores = RoutedStores::writer_only(Arc::new(db.store()));
    let state = state_over(&config, Some(stores));
    let mcp = McpState::shared(&state);
    let credential = PersistRequest {
        user_id: "amy",
        server_id: "docs",
        access_token: "stored",
        refresh_token: Some("rotated"),
        expires_in: Some(3600),
        scopes: None,
        identity_binding_proof: Some("proof"),
    };
    let rows = &mcp.tokens.credentials;
    rows.persist(&credential).await.unwrap();
    let saved = rows.read_credential("amy", "docs").await.unwrap().unwrap();
    assert_eq!(
        saved.refresh_token,
        CredentialValue::Text("rotated".to_owned())
    );
    assert_eq!(
        saved.identity_binding_proof,
        CredentialValue::Text("proof".to_owned())
    );
    let store = &mcp.tokens.resolver.collaborators.oauth_token_store;
    let token = store.fetch("amy", "docs").await.unwrap().unwrap();
    assert_eq!(token.access_token.expose_secret(), "stored");
    drop(mcp);
    drop(state);
    db.close().await;
}
