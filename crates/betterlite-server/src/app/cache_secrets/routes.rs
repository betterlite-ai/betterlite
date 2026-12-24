use std::sync::Arc;

use axum::Router;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;

use crate::cache_routes::live::{LiveResponseCache, SlotCache};
use crate::cache_routes::{CacheRoutesState, router as cache_admin_router};
use crate::cache_settings_read::overlay::ProcessEnvironment;
use crate::cache_settings_read::route::{
    CacheSettingsReadState, router as settings_read_router, stored_cipher,
};
use crate::cache_settings_read::stored::{CacheConfigStore, DatabaseCacheConfigStore};
use crate::cache_settings_test::route::{CacheTestState, router as connection_test_router};
use crate::cache_settings_test::saved::SavedCacheConfig;
use crate::cache_settings_update::audit::SinkCacheSettingsAudit;
use crate::cache_settings_update::manager::CacheReinit;
use crate::cache_settings_update::route::{
    CacheSettingsUpdateState, StoreModelInDbSettings, router as settings_update_router,
};
use crate::cache_settings_update::store::CacheConfigRepository;
use crate::shared_ports::cache::ResponseCacheReinit;
use crate::state::ServerState;
use crate::state::audit_sink;

// LiteLLM's route tables leave out the paths the four cache routers serve, so the route-match stage admits them from here
pub const CACHE_PATHS: [&str; 6] = [
    "/cache/settings",
    "/cache/settings/test",
    "/cache/ping",
    "/cache/delete",
    "/cache/redis/info",
    "/cache/flushall",
];

// What POST /cache/settings writes through: the cache_config row, the live cache rebuild and the storage flag
pub struct CacheWrites {
    pub repository: Option<Arc<dyn CacheConfigRepository>>,
    pub reinit: Arc<dyn CacheReinit>,
    pub store_model_in_db: Arc<dyn StoreModelInDbSettings>,
}

// LiteLLM's store_model_in_db global as B1653's routes read it: the flag start resolved, or general_settings' own key
pub struct LoadedStoreModelInDb {
    pub config: Arc<ProxyConfigState>,
}

impl StoreModelInDbSettings for LoadedStoreModelInDb {
    fn store_model_in_db(&self) -> bool {
        self.config.store_model_in_db_enabled()
    }
}

pub fn cache_routes(state: &Arc<ServerState>) -> Router {
    let database = state.shared.db.as_ref().map(|store| {
        Arc::new(DatabaseCacheConfigStore {
            store: Arc::clone(store),
            availability: Availability::default(),
        })
    });
    let writes = CacheWrites {
        repository: database
            .as_ref()
            .map(|store| -> Arc<dyn CacheConfigRepository> {
                Arc::<DatabaseCacheConfigStore>::clone(store)
            }),
        // the one rebuild B8384's database reload runs too, so a save and a reload replace the same Shared.response_cache
        reinit: Arc::<ResponseCacheReinit>::clone(&state.shared.cache_reinit),
        store_model_in_db: Arc::new(LoadedStoreModelInDb {
            config: Arc::clone(&state.shared.proxy_config),
        }),
    };
    let config_store = database.map(|store| -> Arc<dyn CacheConfigStore> { store });
    routes_over(state, config_store, writes)
}

// Each router's state is built once here, so each of the four routers is merged once
pub fn routes_over(
    state: &Arc<ServerState>,
    config_store: Option<Arc<dyn CacheConfigStore>>,
    writes: CacheWrites,
) -> Router {
    let cipher = stored_cipher(state.config.general_settings.cipher.clone());
    let read = CacheSettingsReadState::new(
        config_store,
        state.config.general_settings.cipher.clone(),
        Arc::new(ProcessEnvironment),
    );
    let connection_test = CacheTestState {
        saved: state
            .shared
            .db
            .as_ref()
            .map(|store| -> Arc<dyn SavedCacheConfig> { Arc::<PostgresStore>::clone(store) }),
        cipher: Arc::clone(&cipher),
        redis_factory: Arc::clone(&state.shared.redis.factory),
        environment: state.shared.environment.clone(),
    };
    // a copy of the cache taken here would keep answering for the cache POST /cache/settings replaced
    let response_cache = Arc::clone(&state.shared.response_cache);
    let live: Arc<dyn LiveResponseCache> = Arc::new(SlotCache {
        get: move || response_cache.live(),
        clock: Arc::clone(&state.shared.cache_reinit.env.clock),
    });
    Router::new()
        .merge(settings_read_router(read))
        .merge(connection_test_router(connection_test))
        .merge(settings_update_router(update_state(state, writes, cipher)))
        .merge(cache_admin_router(CacheRoutesState { cache: live }))
}

// B8384's database reload calls init_from_db on Shared.cache_settings, so the route saves into that one manager
fn update_state(
    state: &Arc<ServerState>,
    writes: CacheWrites,
    cipher: Arc<DbCipher>,
) -> CacheSettingsUpdateState {
    let audit = audit_sink::Slot::parts(state);
    CacheSettingsUpdateState {
        repository: writes.repository,
        cipher,
        manager: Arc::clone(&state.shared.cache_settings),
        reinit: writes.reinit,
        audit: Arc::new(SinkCacheSettingsAudit {
            sink: Arc::clone(&audit.sink),
        }),
        spawner: Arc::clone(&audit.spawner),
        store_model_in_db: writes.store_model_in_db,
    }
}
