use std::sync::{Arc, Mutex};

use betterlite_auth::agent_access::error::AgentAccessError;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::clock::SystemClock;
use betterlite_auth::auth_invalidation::transport::PubSubTransport;
use betterlite_auth::auth_key_lookup::KeyLookups;
use betterlite_auth::auth_key_lookup::database::DatabaseKeySource;
use betterlite_auth::auth_key_lookup::permission::PermissionSource;
use betterlite_auth::auth_key_lookup::reader::KeyReader;
use betterlite_auth::auth_pubsub::{endpoint::RedisAuthPubSub, publish::PublishTasks};
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::types::Config;
use betterlite_db::combined_key_read::grace::DeprecatedKeyCache;
use betterlite_db::database_failures::gate::LoopBoundSemaphore;
use betterlite_db::migration_ledger::lock::SystemJitter;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_server_mcp::mcp::live_admission::live_store::LiveAdmittedKeyStore;
use betterlite_server_mcp::mcp::live_admission::{
    AdmissionRejection, LiveAdmission, LiveAdmissionSettings,
};
use secrecy::{ExposeSecret as _, SecretString};

use super::scope::AgentOnly;
use crate::state::auth_key_lookup::failure_hook::DbFailureAlerts;
use crate::state::central_auth_checks::build::{GatewayCache, tracker};
use crate::state::shared::{Shared, shared_stores};

pub(super) struct KeyReload {
    lookups: KeyLookups,
    database: Option<Arc<PostgresStore>>,
    master_key: Option<SecretString>,
}

impl KeyReload {
    pub(super) fn new(config: &Config, shared: &Shared, teams: &TeamLookup) -> Self {
        let mut lookups = KeyLookups {
            reader: reader(config, shared),
            cache: Arc::<GatewayCache>::clone(&shared.auth_cache),
            writer: Arc::new(AuthInvalidation {
                auth: Arc::<GatewayCache>::clone(&shared.auth_cache),
                usage: None,
                spend: Arc::<DualCache<LocalMemoryOps>>::clone(&shared.spend_counter_cache),
                transport: Arc::new(PubSubTransport::<RedisAuthPubSub> {
                    tasks: PublishTasks::default(),
                    endpoint: None,
                }),
                clock: Arc::new(SystemClock),
                access_group_ttl: config.sections.auth_invalidation.access_group_ttl,
            }),
            permissions: None,
        };
        if let Some(database) = &teams.database {
            lookups.permissions = Some(Arc::new(PermissionSource {
                cache: Arc::clone(&teams.permission_cache),
                normal: Arc::clone(&database.permission_reader),
                writer: Arc::clone(&database.permission_writer),
            }));
        }
        Self {
            lookups,
            database: shared.db.clone(),
            master_key: config.general_settings.master_key.clone(),
        }
    }

    pub(super) async fn reload(
        &self,
        users: &UserLookup,
        key_hash: &SecretString,
        check_db_only: bool,
    ) -> Result<UserAPIKeyAuth, AgentAccessError> {
        let live = LiveAdmission {
            store: LiveAdmittedKeyStore {
                keys: &self.lookups,
                users,
                database: self.database.as_deref(),
                clock: SystemClock,
            },
            gates: AgentOnly,
            settings: LiveAdmissionSettings {
                master_key: self.master_key.clone(),
                admin_name: LITELLM_PROXY_ADMIN_NAME.to_owned(),
            },
        };
        live.reload_admitted_key(key_hash.expose_secret(), check_db_only)
            .await
            .map_err(|error| match error {
                AdmissionRejection::Http { status, detail } => {
                    AgentAccessError::Rejected { status, detail }
                }
                AdmissionRejection::Subject(_)
                | AdmissionRejection::KeyRead(_)
                | AdmissionRejection::Gate(_) => AgentAccessError::Rejected {
                    status: 500,
                    detail: error.to_string(),
                },
            })
    }
}

fn reader(config: &Config, shared: &Shared) -> Option<Arc<KeyReader>> {
    let stores = shared_stores(shared)?;
    let jitter = SystemJitter::try_new()
        .inspect_err(|error| {
            tracing::error!(%error, "could not initialize the agent key reader");
        })
        .ok()?;
    let tasks = &shared.http.tracker;
    let settings = &config.sections.database_failures;
    let source = DatabaseKeySource {
        stores,
        hook: Arc::<DbFailureAlerts>::clone(&shared.failure_alerts),
        jitter,
        tasks: tasks.clone(),
        deprecated: Arc::new(Mutex::new(DeprecatedKeyCache::default())),
    };
    Some(Arc::new(KeyReader {
        source: Arc::new(source),
        reconnect: None,
        gate: Arc::new(LoopBoundSemaphore {
            value: settings.max_concurrency,
            slot: Mutex::new(None),
        }),
        tracker: Arc::new(tracker()),
        tasks: tasks.clone(),
        default_deadline_seconds: settings.deadline_seconds,
    }))
}
