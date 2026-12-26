mod tests;
use super::{BuildError, Callers, admission::Users};
use crate::app::mcp::oauth_flows::cipher::StoredSealCipher;
use crate::state::auth_key_lookup::failure_hook::DbFailureAlerts;
use crate::state::central_auth_checks::build::{GatewayCache, tracker};
use crate::state::shared::{Shared, shared_stores};
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::clock::SystemClock;
use betterlite_auth::auth_invalidation::transport::PubSubTransport;
use betterlite_auth::auth_key_lookup::KeyLookups;
use betterlite_auth::auth_key_lookup::database::DatabaseKeySource;
use betterlite_auth::auth_key_lookup::reader::KeyReader;
use betterlite_auth::auth_pubsub::{endpoint::RedisAuthPubSub, publish::PublishTasks};
use betterlite_auth::identity_store::{IdentityStore, ports::Dependencies};
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::types::Config;
use betterlite_db::combined_key_read::grace::DeprecatedKeyCache;
use betterlite_db::database_failures::gate::LoopBoundSemaphore;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::mcp::table_access::store::McpTableStore;
use betterlite_db::mcp_stored_contracts::JsonValue;
use betterlite_db::mcp_user_credentials::store::get_user_oauth_credential;
use betterlite_db::migration_ledger::lock::SystemJitter;
use betterlite_http::proxy::{
    ProxiedClient,
    outbound::{OutboundRequest, RequestBody},
};
use betterlite_mcp::oauth_identity_binding::{
    ActiveUserEmail, CredentialReadError, JsonGet, JsonGetError, StoredOAuthCredential,
    UserCredentialStore,
};
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_secrets::secret_codec::OsNonces;
use betterlite_server_mcp::mcp::active_subjects::{
    ActiveSubjectSettings, ActiveSubjects, UserRowSource, live_store::LiveSubjectStore,
    user_reload::ActiveUserLoad as _,
};
use betterlite_server_mcp::mcp::outbound_credentials::SystemWallClock;
use http::{HeaderMap, Method};
use std::fmt::Display;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use url::Url;
pub(super) fn store(
    users: &Users,
    config: &Config,
    shared: &Shared,
) -> Result<LiveSubjectStore, BuildError> {
    let reader = shared_stores(shared)
        .map(|stores| key_reader(config, shared, stores))
        .transpose()?;
    let cache = &shared.auth_cache;
    let writer = Arc::new(AuthInvalidation {
        auth: Arc::<GatewayCache>::clone(cache),
        usage: None,
        spend: Arc::<DualCache<LocalMemoryOps>>::clone(&shared.spend_counter_cache),
        transport: Arc::new(PubSubTransport::<RedisAuthPubSub> {
            tasks: PublishTasks::default(),
            endpoint: None,
        }),
        clock: Arc::new(SystemClock),
        access_group_ttl: config.sections.auth_invalidation.access_group_ttl,
    });
    let permissions = Arc::new(users.clone());
    let keys = KeyLookups {
        reader: reader.clone(),
        cache: Arc::<GatewayCache>::clone(cache),
        writer: Arc::<AuthInvalidation>::clone(&writer),
        permissions: Some(Arc::<Users>::clone(&permissions)),
    };
    let dependencies = Dependencies {
        reader,
        cache: Arc::<GatewayCache>::clone(cache),
        permissions,
        writer,
    };
    Ok(LiveSubjectStore {
        key_lookups: Arc::new(keys),
        user_lookup: Arc::clone(&users.lookup),
        identities: IdentityStore::new(dependencies, None, false),
        database: shared.db.clone(),
        clock: Arc::new(SystemWallClock),
    })
}
fn key_reader(
    config: &Config,
    shared: &Shared,
    stores: RoutedStores,
) -> Result<Arc<KeyReader>, BuildError> {
    let limits = &config.sections.database_failures;
    let tasks = &shared.http.tracker;
    let source = DatabaseKeySource {
        stores,
        hook: Arc::<DbFailureAlerts>::clone(&shared.failure_alerts),
        jitter: SystemJitter::try_new()?,
        tasks: tasks.clone(),
        deprecated: Arc::new(Mutex::new(DeprecatedKeyCache::default())),
    };
    let gate = LoopBoundSemaphore {
        value: limits.max_concurrency,
        slot: Mutex::new(None),
    };
    Ok(Arc::new(KeyReader {
        source: Arc::new(source),
        reconnect: None,
        gate: Arc::new(gate),
        tracker: Arc::new(tracker()),
        tasks: tasks.clone(),
        default_deadline_seconds: limits.deadline_seconds,
    }))
}
pub(super) fn active(
    store: &LiveSubjectStore,
    settings: &ActiveSubjectSettings,
    config: &Config,
) -> ActiveSubjects<LiveSubjectStore> {
    let shared = LiveSubjectStore {
        key_lookups: Arc::clone(&store.key_lookups),
        user_lookup: Arc::clone(&store.user_lookup),
        identities: store.identities.clone(),
        database: store.database.clone(),
        clock: Arc::clone(&store.clock),
    };
    ActiveSubjects {
        store: shared,
        settings: settings.clone(),
        secret: config.general_settings.cipher.signing_key.clone(),
        clock: Arc::clone(&store.clock),
        nonces: Arc::new(OsNonces),
    }
}
impl ActiveUserEmail for Callers {
    async fn active_user_email(&self, user_id: &str) -> Option<String> {
        self.bridge
            .subjects
            .load_active_user(user_id, UserRowSource::Cache)
            .await
            .ok()?
            .user_email
    }
}
pub struct Credentials {
    pub(super) stores: Option<RoutedStores>,
    pub(super) cipher: Arc<StoredSealCipher>,
}
impl UserCredentialStore for Credentials {
    async fn oauth_credential(
        &self,
        user_id: &str,
        server_id: &str,
    ) -> Result<Option<StoredOAuthCredential>, CredentialReadError> {
        let Some(stores) = &self.stores else {
            return Ok(None);
        };
        let failed = |error: &dyn Display| CredentialReadError {
            message: error.to_string(),
        };
        let rows = McpTableStore::new(Some(stores.client()), redis_config_change_publisher(None))
            .map_err(|error| failed(&error))?;
        let row = get_user_oauth_credential(&rows, &self.cipher.cipher, user_id, server_id)
            .await
            .map_err(|error| failed(&error))?;
        Ok(row.map(|payload| StoredOAuthCredential {
            refresh_token: payload.refresh_token,
            identity_binding_proof: payload.identity_binding_proof,
        }))
    }
}
pub struct Documents(pub ProxiedClient);
impl JsonGet for Documents {
    async fn get_json(&self, url: &str) -> Result<JsonValue, JsonGetError> {
        let failure = |error: &dyn Display| JsonGetError {
            message: error.to_string(),
        };
        let request = OutboundRequest {
            method: Method::GET,
            url: Url::parse(url).map_err(|error| failure(&error))?,
            query: Vec::new(),
            headers: HeaderMap::new(),
            body: RequestBody::Empty,
            deadline: Duration::from_secs(600),
        };
        let stream = self
            .0
            .send_following(request)
            .await
            .map_err(|error| failure(&error))?;
        let response = stream
            .buffered(self.0.limits.body_bytes)
            .await
            .map_err(|error| failure(&error))?;
        if !(200..300).contains(&response.status) {
            return Err(failure(&format!("HTTP {}", response.status)));
        }
        serde_json::from_slice(&response.body).map_err(|error| failure(&error))
    }
}
