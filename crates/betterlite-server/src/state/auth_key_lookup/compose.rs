use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_key_lookup::cache::{KeyCache, KeyCacheWriter};
use betterlite_auth::auth_key_lookup::database::DatabaseKeySource;
use betterlite_auth::auth_key_lookup::permission::{KeyPermissionLookup, PermissionSource};
use betterlite_auth::auth_key_lookup::reader::KeyReader;
use betterlite_auth::auth_key_lookup::{HashedKeyAuthenticator, KeyAuthenticator, KeyLookups};
use betterlite_auth::auth_prefetch::permission::lookup::ObjectPermissionCache;
use betterlite_auth::auth_prefetch::permission::store::ObjectPermissionStore;
use betterlite_auth::identity_store::ports::{KeyObjectCache, Ports};
use betterlite_auth::master_database_auth::ports::MasterKeyCacheSink;
use betterlite_auth::resolved_key::auth::{AuthError, UserAPIKeyAuth};
use betterlite_db::combined_key_read::grace::DeprecatedKeyCache;
use betterlite_db::database_failures::gate::LoopBoundSemaphore;
use betterlite_db::migration_ledger::lock::SystemJitter;
use betterlite_db::postgres_store::session::PostgresStore;
use tokio_util::task::TaskTracker;

use super::Installed;
use super::error::InstallError;
use super::failure_hook::AlertsKeyFailureHook;
use super::master_sink::CachedMasterKey;
use crate::app::spend::cli_writer_store;
use crate::state::ServerState;
use crate::state::central_auth_checks::build;
use crate::state::central_auth_checks::build::stores::{invalidation_writer, permission_store};
use crate::state::end_user_identity::production_cache;

// The one set of parts both readers share: the identity store validates, the authenticator answers the consent route.
pub(super) fn compose(
    state: &Arc<ServerState>,
    tasks: &TaskTracker,
) -> Result<Arc<dyn KeyAuthenticator>, InstallError> {
    let _publishing = state
        .auth_key_lookup
        .publishing
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(authenticator) = state.auth_key_lookup.authenticator() {
        return Ok(authenticator);
    }
    let store = cli_writer_store(state).ok_or(InstallError::NoDatabase)?;
    let cache = production_cache(&state.config.sections.auth_cache).ok_or(InstallError::Cache)?;
    let invalidation = invalidation_writer(state, &cache).ok_or(InstallError::Invalidation)?;
    let writer: Arc<dyn KeyCacheWriter> = Arc::<AuthInvalidation>::clone(&invalidation);
    let permissions = permission_source(state, &store, &cache, tasks);
    let reader = Arc::new(key_reader(state, &store, tasks)?);
    let key_cache: Arc<dyn KeyCache> = Arc::<build::GatewayCache>::clone(&cache);
    install_identity_ports(state, &reader, &key_cache, &permissions, &writer)?;
    install_master_cache(state, &writer, tasks);
    let cell = &state.auth_key_lookup.invalidation;
    if cell.set(invalidation).is_err() {
        tracing::error!("the key invalidation was already installed");
    }
    let authenticator: Arc<dyn KeyAuthenticator> = Arc::new(HashedKeyAuthenticator {
        lookups: Arc::new(KeyLookups {
            reader: Some(reader),
            cache: key_cache,
            writer,
            permissions: Some(permissions),
        }),
    });
    *state
        .auth_key_lookup
        .installed
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Installed::Ready(Arc::clone(&authenticator));
    Ok(authenticator)
}

fn permission_source(
    state: &Arc<ServerState>,
    store: &Arc<PostgresStore>,
    cache: &Arc<build::GatewayCache>,
    tasks: &TaskTracker,
) -> Arc<dyn KeyPermissionLookup> {
    let settings = &state.end_user_identity.validation.settings;
    let normal: Arc<dyn ObjectPermissionStore> = Arc::new(permission_store(store, settings, tasks));
    let routed: Arc<dyn ObjectPermissionStore> = Arc::new(permission_store(store, settings, tasks));
    let permission_cache: Arc<dyn ObjectPermissionCache> = Arc::<build::GatewayCache>::clone(cache);
    Arc::new(PermissionSource {
        cache: permission_cache,
        normal,
        writer: routed,
    })
}

fn key_reader(
    state: &Arc<ServerState>,
    store: &Arc<PostgresStore>,
    tasks: &TaskTracker,
) -> Result<KeyReader, InstallError> {
    Ok(KeyReader {
        source: Arc::new(DatabaseKeySource {
            store: store.as_ref().clone(),
            hook: Arc::new(AlertsKeyFailureHook {
                alerts: Arc::clone(&state.virtual_key_auth.central_ports.alerts),
            }),
            jitter: SystemJitter::try_new()?,
            tasks: tasks.clone(),
            deprecated: Arc::new(Mutex::new(DeprecatedKeyCache::default())),
        }),
        reconnect: None,
        gate: Arc::new(LoopBoundSemaphore {
            value: state.config.sections.database_failures.max_concurrency,
            slot: Mutex::new(None),
        }),
        tracker: Arc::new(build::tracker()),
        tasks: tasks.clone(),
        default_deadline_seconds: state.config.sections.database_failures.deadline_seconds,
    })
}

fn install_identity_ports(
    state: &Arc<ServerState>,
    reader: &Arc<KeyReader>,
    cache: &Arc<dyn KeyCache>,
    permissions: &Arc<dyn KeyPermissionLookup>,
    writer: &Arc<dyn KeyCacheWriter>,
) -> Result<(), InstallError> {
    let key_object: Arc<dyn KeyObjectCache> = Arc::new(KeyObjectReader {
        cache: Arc::clone(cache),
    });
    state.identity_store.install(Ports {
        reader: Some(Arc::clone(reader)),
        cache: Some(key_object),
        permissions: Some(Arc::clone(permissions)),
        writer: Some(Arc::clone(writer)),
    })?;
    Ok(())
}

// The master branch's scheduled copy lands in the same cache the identity store reads, so no row is needed for it.
fn install_master_cache(
    state: &Arc<ServerState>,
    writer: &Arc<dyn KeyCacheWriter>,
    tasks: &TaskTracker,
) {
    let sink: Arc<dyn MasterKeyCacheSink> = Arc::new(CachedMasterKey {
        writer: Arc::clone(writer),
        tasks: tasks.clone(),
    });
    *state
        .master_database_auth
        .cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(sink);
}

// The identity store's port decodes a null optional into a flatten error, so the key cache read it delegates to strips nulls first.
struct KeyObjectReader {
    cache: Arc<dyn KeyCache>,
}

#[async_trait]
impl KeyObjectCache for KeyObjectReader {
    async fn read_key_object(
        &self,
        hashed_token: &str,
    ) -> Result<Option<UserAPIKeyAuth>, AuthError> {
        Ok(self.cache.read_key(hashed_token).await)
    }
}
