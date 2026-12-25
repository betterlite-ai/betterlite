use std::convert::Infallible;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::agent_policy::AgentResponse as PolicyAgent;
use betterlite_auth::agent_store::{AgentIdentityStore, agent};
use betterlite_auth::auth_cache::AuthCache;
use betterlite_auth::auth_user_lookup::cache::UserCache;
use betterlite_auth::identity::{AgentIdentityFailure, FailureCode};
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_redact::structured::SensitiveDataMasker;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server_base::management_admins::adapters::{LookupUserReads, PostgresTeamReads};
use betterlite_server_base::management_admins::ports::TeamReads;
use betterlite_server_base::management_admins::scope::AdminCaller;
use betterlite_server_base::management_rbac::guard::AdminPrivileges;
use betterlite_server_base::management_rbac::store::StorePrivileges;
use betterlite_server_mcp::agent_endpoints::agent_writes::pg::PgAgentWriteStore;
use betterlite_server_mcp::agent_endpoints::identity_admin::routes::IdentityStatusReads;
use betterlite_server_mcp::agent_persistence::AgentStore;
use betterlite_server_mcp::agent_persistence::change_publisher::ConfigSyncAgentPublisher;

use crate::app::agents::services::AgentServices;
use crate::state::ServerState;
use crate::state::end_user_identity::wall_clock;
use crate::state::shared::Shared;

// safe_dumps caps the stored agent JSON at LiteLLM's DEFAULT_MAX_RECURSE_DEPTH default
const MAX_JSON_DEPTH: usize = 100;

// B4781's status reads: LiteLLM builds the store without a database too, and its read then fails as policy_unavailable
#[derive(Clone)]
pub struct StoreIdentityStatus {
    pub store: Option<AgentIdentityStore>,
}

impl IdentityStatusReads for StoreIdentityStatus {
    async fn agent(&self, agent_id: &str) -> Result<Option<PolicyAgent>, AgentIdentityFailure> {
        match &self.store {
            Some(store) => agent::load(store, agent_id).await,
            None => Err(AgentIdentityFailure {
                code: FailureCode::PolicyUnavailable,
                message: String::from("Agent policy could not be loaded"),
            }),
        }
    }
}

// B4777's store with the publisher that tells peer proxies to reload agents; LiteLLM builds it without a database too
#[must_use]
pub fn write_store(shared: &Shared) -> PgAgentWriteStore<ConfigSyncAgentPublisher> {
    // a store without a pool answers NoDbConnected, and the routes check for a database before they write
    let store = shared
        .db
        .as_ref()
        .map_or(PostgresStore { pool: None }, |database| {
            database.as_ref().clone()
        });
    PgAgentWriteStore {
        store: AgentStore {
            store,
            masker: SensitiveDataMasker::default(),
            max_json_depth: MAX_JSON_DEPTH,
            publisher: ConfigSyncAgentPublisher {
                publish: redis_config_change_publisher(shared.redis.usage.clone()),
            },
        },
    }
}

// B863's admin check, which the agents feature switch asks when it exempts team and org admins
pub struct ServerPrivileges {
    pub users: Option<LookupUserReads>,
    pub teams: Option<PostgresTeamReads>,
    pub cache: Arc<dyn UserCache>,
}

#[async_trait]
impl AdminPrivileges for ServerPrivileges {
    type Failure = Infallible;

    async fn has_admin_privileges(&self, caller: &AdminCaller<'_>) -> Result<bool, Infallible> {
        let Some(users) = &self.users else {
            // the user lookup is missing only when its redactor failed to build, so only a proxy admin passes
            return Ok(caller.proxy_admin);
        };
        let reads = StorePrivileges {
            users,
            teams: self.teams.as_ref().map(|teams| -> &dyn TeamReads { teams }),
            cache: Arc::clone(&self.cache),
        };
        reads.has_admin_privileges(caller).await
    }
}

// the proxy's user and team reads with user_api_key_cache, the cache LiteLLM's feature check passes
#[must_use]
pub fn privileges(state: &ServerState, services: &AgentServices) -> ServerPrivileges {
    let shared = &state.shared;
    let management_ttl = state
        .end_user_identity
        .validation
        .settings
        .cache
        .management_object_ttl;
    let cache: Arc<dyn UserCache> =
        Arc::<AuthCache<DualCache<LocalMemoryOps>>>::clone(&shared.auth_cache);
    ServerPrivileges {
        users: services
            .callers
            .users
            .as_ref()
            .map(|lookup| LookupUserReads {
                lookup: Arc::clone(lookup),
                clock: wall_clock(),
                management_ttl,
            }),
        teams: shared.db.as_ref().map(|database| PostgresTeamReads {
            store: database.as_ref().clone(),
        }),
        cache,
    }
}
