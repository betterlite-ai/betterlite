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
use betterlite_config::sections::database_failures::Settings;
use betterlite_db::auth_reconnect::serving::ServingReconnect;
use betterlite_db::combined_key_read::grace::DeprecatedKeyCache;
use betterlite_db::database_failures::gate::{DbLookupStallTracker, LoopBoundSemaphore};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::migration_ledger::lock::{LockError, SystemJitter};
use tokio_util::task::TaskTracker;

use super::error::InstallError;
use super::failure_hook::DbFailureAlerts;
use super::master_sink::CachedMasterKey;
use crate::state::ServerState;
use crate::state::central_auth_checks::build;
use crate::state::central_auth_checks::build::stores::{invalidation_writer, permission_store};
use crate::state::end_user_identity::production_cache;
use crate::state::shared::{Shared, shared_stores};

// The one composition the slot hands out: the authenticator a request reads through and the cache and invalidation the management routes evict.
pub(crate) struct Composed {
    pub(crate) authenticator: Arc<dyn KeyAuthenticator>,
    pub(crate) invalidation: Arc<AuthInvalidation>,
    pub(crate) cache: Arc<build::GatewayCache>,
}

// The one set of parts both readers share: the identity store validates, the authenticator answers the consent route.
pub(super) fn compose(
    state: &Arc<ServerState>,
    tasks: &TaskTracker,
) -> Result<Composed, InstallError> {
    let shared = &state.shared;
    let (stores, reconnect) = shared_stores(shared)
        .zip(shared.db_reconnect.as_ref())
        .ok_or(InstallError::NoDatabase)?;
    let cache = production_cache(&state.config.sections.auth_cache).ok_or(InstallError::Cache)?;
    let invalidation = invalidation_writer(state, &cache).ok_or(InstallError::Invalidation)?;
    let writer: Arc<dyn KeyCacheWriter> = Arc::<AuthInvalidation>::clone(&invalidation);
    let permissions = permission_source(state, &stores, &cache, tasks);
    let reader = shared.tracked_key_reader(
        &state.config.sections.database_failures,
        (stores, reconnect),
        tasks,
        Arc::clone(&state.lookup_stalls),
    )?;
    let key_cache: Arc<dyn KeyCache> = Arc::<build::GatewayCache>::clone(&cache);
    install_identity_ports(state, &reader, &key_cache, &permissions, &writer)?;
    install_master_cache(state, &writer, tasks);
    let authenticator: Arc<dyn KeyAuthenticator> = Arc::new(HashedKeyAuthenticator {
        lookups: Arc::new(KeyLookups {
            reader: Some(reader),
            cache: key_cache,
            writer,
            permissions: Some(permissions),
        }),
    });
    Ok(Composed {
        authenticator,
        invalidation,
        cache,
    })
}

fn permission_source(
    state: &Arc<ServerState>,
    stores: &RoutedStores,
    cache: &Arc<build::GatewayCache>,
    tasks: &TaskTracker,
) -> Arc<dyn KeyPermissionLookup> {
    let settings = &state.end_user_identity.validation.settings;
    let store = |use_writer| -> Arc<dyn ObjectPermissionStore> {
        let mut permissions = permission_store(stores, settings, tasks, use_writer);
        permissions.context.tracker = Arc::clone(&state.lookup_stalls);
        Arc::new(permissions)
    };
    let permission_cache: Arc<dyn ObjectPermissionCache> = Arc::<build::GatewayCache>::clone(cache);
    Arc::new(PermissionSource {
        cache: permission_cache,
        normal: store(false),
        writer: store(true),
    })
}

impl Shared {
    pub(crate) fn key_reader(
        &self,
        limits: &Settings,
        stores: RoutedStores,
        reconnect: &Arc<ServingReconnect>,
        tasks: &TaskTracker,
    ) -> Result<Arc<KeyReader>, LockError> {
        self.tracked_key_reader(
            limits,
            (stores, reconnect),
            tasks,
            Arc::new(build::tracker()),
        )
    }

    fn tracked_key_reader(
        &self,
        limits: &Settings,
        (stores, reconnect): (RoutedStores, &Arc<ServingReconnect>),
        tasks: &TaskTracker,
        tracker: Arc<DbLookupStallTracker>,
    ) -> Result<Arc<KeyReader>, LockError> {
        let transport = Arc::clone(reconnect);
        Ok(Arc::new(KeyReader {
            source: Arc::new(DatabaseKeySource {
                stores,
                reconnect: Arc::clone(reconnect),
                hook: Arc::<DbFailureAlerts>::clone(&self.failure_alerts),
                jitter: SystemJitter::try_new()?,
                tasks: tasks.clone(),
                deprecated: Arc::new(Mutex::new(DeprecatedKeyCache::default())),
            }),
            reconnect: Some(Arc::new(move || Box::new(Arc::clone(&transport)))),
            gate: Arc::new(LoopBoundSemaphore {
                value: limits.max_concurrency,
                slot: Mutex::new(None),
            }),
            tracker,
            tasks: tasks.clone(),
            default_deadline_seconds: limits.deadline_seconds,
        }))
    }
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
