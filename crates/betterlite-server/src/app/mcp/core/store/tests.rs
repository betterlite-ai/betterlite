#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_mcp::dcr_hydration::{DcrClientStore as _, StoreReadError};
use betterlite_mcp::oauth_metadata_cache::{CacheFill, CacheKey, NEGATIVE_TTL_SECONDS};
use betterlite_mcp::oauth_state::SealCipher as _;
use betterlite_mcp::registry_reload::ports::CacheInvalidator as _;
use tokio::time::Instant;

use crate::app::mcp::state::McpState;
use crate::routes::tests::{empty_config, state_for, state_over};

#[tokio::test]
async fn no_database_is_a_missing_registration() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let dcr = &mcp.core.registry.parts.dcr;
    assert_eq!(dcr.store.client_credentials("docs").await.unwrap(), None);
    assert!(dcr.load_store_credentials("docs").await.is_none());
}

#[tokio::test]
async fn sealed_credentials_round_trip_and_garbage_is_rejected() {
    let lookup = BTreeMap::from([("LITELLM_SALT_KEY".to_owned(), "salt".to_owned())]);
    let config = ConfigLoader { lookup }.load("{}").unwrap();
    let state = state_for(&config);
    let mcp = McpState::shared(&state);
    let cipher = &mcp.core.decryptor;
    let sealed = cipher.encrypt("secret");
    assert_ne!(sealed, "secret");
    assert_eq!(
        cipher.decrypt(&sealed, "client_secret").as_deref(),
        Some("secret")
    );
    assert_eq!(cipher.decrypt("garbage", "client_secret"), None);
}

#[tokio::test]
async fn registry_invalidation_reaches_the_area_metadata_cache() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let cache = &mcp.core.oauth_metadata;
    let key = CacheKey {
        server_id: "docs".to_owned(),
        resource_url: "https://docs.example.org/mcp".to_owned(),
    };
    let slot = cache.enter_fetch(&key).await;
    let generation = cache.generation(&key.server_id);
    state
        .shared
        .mcp_registry
        .parts
        .invalidator
        .invalidate_server(&key.server_id);
    let stale_fill = CacheFill {
        payload: None,
        ttl_seconds: NEGATIVE_TTL_SECONDS,
    };
    assert!(!cache.store(&key, generation, stale_fill, Instant::now()));
    drop(slot);
}

#[tokio::test]
async fn shared_database_read_errors_keep_their_source() {
    let store = Arc::new(PostgresStore { pool: None });
    let state = state_over(&empty_config(), Some(RoutedStores::writer_only(store)));
    let mcp = McpState::shared(&state);
    let dcr = &mcp.core.registry.parts.dcr;
    let error = dcr.store.client_credentials("docs").await.unwrap_err();
    assert!(matches!(
        error,
        StoreReadError::Read {
            source: McpTableError::Database(DbError::NoDbConnected)
        }
    ));
}

#[tokio::test]
async fn the_boot_database_stays_attached() {
    let store = Arc::new(PostgresStore { pool: None });
    let state = state_over(&empty_config(), Some(RoutedStores::writer_only(store)));
    let boot = Arc::new(PostgresStore { pool: None });
    state
        .shared
        .mcp_registry
        .attach_database(RoutedStores::writer_only(Arc::clone(&boot)))
        .unwrap();
    let mcp = McpState::shared(&state);
    let installed = mcp.core.registry.parts.database.get().unwrap();
    assert!(Arc::ptr_eq(&installed.writer, &boot));
}
