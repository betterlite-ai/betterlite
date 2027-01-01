pub mod config_file;
pub mod embedder;
pub mod group_writer;
pub mod kill_switch;
pub mod public_groups;
pub mod settings;
pub mod stores;
mod tests;

use std::convert::Infallible;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::http::StatusCode;
use axum::http::header::ALLOW;
use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_redact::structured::SensitiveDataMasker;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server_base::audit_events::sink::AuditEventSink;
use betterlite_server_base::management_admins::scope::AdminCaller;
use betterlite_server_base::management_rbac::guard::AdminPrivileges;
use betterlite_server_mcp::agent_credentials::response::JwtAgentSettings;
use betterlite_server_mcp::agent_daily_activity::ports::AgentFeatures;
use betterlite_server_mcp::agent_daily_activity::postgres::AgentDatabase;
use betterlite_server_mcp::agent_daily_activity::scope::AgentActivityResolver;
use betterlite_server_mcp::agent_endpoints::admin_actions::ports::{
    AgentRowLookup, DeliveringTrigger,
};
use betterlite_server_mcp::agent_endpoints::admin_actions::{AgentAdminState, agent_admin_routes};
use betterlite_server_mcp::agent_endpoints::agent_listing::agent_read_routes;
use betterlite_server_mcp::agent_endpoints::agent_listing::state::{
    AgentReadServices, AgentReadState,
};
use betterlite_server_mcp::agent_endpoints::agent_reads::features::StoreAgentFeatureGate;
use betterlite_server_mcp::agent_endpoints::agent_reads::postgres::PgAgentReads;
use betterlite_server_mcp::agent_endpoints::agent_writes::pg::PgAgentWriteStore;
use betterlite_server_mcp::agent_endpoints::agent_writes::state::AgentWriteState;
use betterlite_server_mcp::agent_endpoints::agent_writes::{agent_write_routes, proxy_urls};
use betterlite_server_mcp::agent_endpoints::health::PooledHealthTransport;
use betterlite_server_mcp::agent_endpoints::identity_admin::issuers::IdentitySettings;
use betterlite_server_mcp::agent_endpoints::identity_admin::routes::agent_identity_routes;
use betterlite_server_mcp::agent_persistence::AgentStore;
use betterlite_server_mcp::agent_persistence::change_publisher::ConfigSyncAgentPublisher;

use self::embedder::InferenceAgentEmbedders;
use self::group_writer::SettingsGroupWriter;
use self::group_writer::database::CommitOrder;
use self::kill_switch::ServerKillSwitchClient;
use self::public_groups::{PublicAgentGroups, ServerAgentListSettings};
use self::settings::{identity_settings, jwt_agent_settings};
use self::stores::{DatabaseAgentRows, StoreIdentityStatus};
use super::services::{AgentServices, ServerAccess};
use crate::app::inference::router_calls::embedder::router_embedder;
use crate::app::inference::router_calls::error::RouterCallsError;
use crate::routes::agent_daily_activity::{AdminReads, resolver};
use crate::state::ServerState;
use crate::state::shared::shared_stores;

// the json_safe_dumps depth B4777 writes the agents table's JSON columns with
const MAX_JSON_DEPTH: usize = 100;

type ActivityResolver =
    AgentActivityResolver<Arc<ServerAccess>, AgentDatabase, AgentFeatures<AdminReads>>;

// the agents feature check reads the same admin privileges as /agent/daily/activity, whose reads only that module can build
struct ActivityPrivileges {
    resolver: Arc<ActivityResolver>,
}

#[async_trait]
impl AdminPrivileges for ActivityPrivileges {
    type Failure = Infallible;

    async fn has_admin_privileges(&self, caller: &AdminCaller<'_>) -> Result<bool, Infallible> {
        self.resolver
            .features
            .privileges
            .has_admin_privileges(caller)
            .await
    }
}

// What every agents route group shares, read from config and Shared once when the agents API mounts.
struct MountedAgents<'mount> {
    state: &'mount Arc<ServerState>,
    services: &'mount AgentServices,
    identity: IdentitySettings,
    jwt: JwtAgentSettings,
    groups: PublicAgentGroups,
    reads: Arc<PgAgentReads>,
    features: Arc<StoreAgentFeatureGate>,
}

// LiteLLM's agents feature: the identity, read, write and admin action routes, each over the state built here.
pub fn agent_routes(
    state: &Arc<ServerState>,
    services: &AgentServices,
) -> Result<Router, RouterCallsError> {
    let config = &state.config;
    let activity = resolver(state, services.callers.users.as_ref());
    let seeded = config.sections.agent_routes.public_agent_groups.clone();
    let mounted = MountedAgents {
        state,
        services,
        identity: identity_settings(config),
        jwt: jwt_agent_settings(config),
        groups: PublicAgentGroups {
            overrides: Arc::clone(&state.shared.config_sync.runtime_overrides),
            seed: seeded,
        },
        reads: Arc::new(PgAgentReads {
            store: state.shared.db.clone(),
        }),
        features: Arc::new(StoreAgentFeatureGate {
            settings: config.sections.management_rbac,
            privileges: Arc::new(ActivityPrivileges { resolver: activity }),
        }),
    };
    let status = StoreIdentityStatus {
        store: services.store.clone(),
    };
    // Edge replaces only a default 405 fallback, and its replacement skips key auth's route admission.
    let identity = agent_identity_routes(mounted.identity.clone(), status)
        .method_not_allowed_fallback(|| async {
            ([(ALLOW, "GET")], StatusCode::METHOD_NOT_ALLOWED)
        });
    Ok(identity
        .merge(agent_read_routes(read_state(&mounted)?))
        .merge(write_routes(&mounted))
        .merge(agent_admin_routes(admin_state(&mounted))))
}

fn read_state(mounted: &MountedAgents<'_>) -> Result<AgentReadState, RouterCallsError> {
    let state = mounted.state;
    let settings = ServerAgentListSettings {
        groups: mounted.groups.clone(),
        jwt: mounted.jwt,
        search: state.config.sections.agent_search.clone(),
    };
    let embedders = InferenceAgentEmbedders {
        router: Arc::clone(&state.shared.router),
        embedder: router_embedder(state)?,
    };
    Ok(AgentReadState::new(AgentReadServices {
        settings: Arc::new(settings),
        reads: Arc::<PgAgentReads>::clone(&mounted.reads),
        registry: Arc::<AgentRegistry>::clone(&mounted.services.agents.registry),
        access: Arc::<ServerAccess>::clone(&mounted.services.access),
        features: Arc::<StoreAgentFeatureGate>::clone(&mounted.features),
        health: Arc::new(PooledHealthTransport {
            client: state.shared.http.clone(),
        }),
        embedders: Arc::new(embedders),
    }))
}

fn write_routes(mounted: &MountedAgents<'_>) -> Router {
    let state = mounted.state;
    let shared = &state.shared;
    // without a database every write route answers its no-database error before the store opens a session
    let stores = shared_stores(shared)
        .unwrap_or_else(|| RoutedStores::writer_only(Arc::new(PostgresStore { pool: None })));
    let store = AgentStore {
        stores,
        masker: SensitiveDataMasker::default(),
        max_json_depth: MAX_JSON_DEPTH,
        publisher: ConfigSyncAgentPublisher {
            publish: redis_config_change_publisher(shared.redis.usage.clone()),
        },
    };
    agent_write_routes(AgentWriteState {
        store: Arc::new(PgAgentWriteStore { store }),
        reads: Arc::clone(&mounted.reads),
        urls: Arc::new(proxy_urls(&state.config)),
        registry: Arc::clone(&mounted.services.agents.registry),
        features: Arc::clone(&mounted.features),
        identity: mounted.identity.clone(),
        jwt: mounted.jwt,
        masker: Arc::new(SensitiveDataMasker::default()),
    })
}

fn admin_state(mounted: &MountedAgents<'_>) -> AgentAdminState {
    let shared = &mounted.state.shared;
    let database = shared.db.is_some().then(|| -> Arc<dyn AgentRowLookup> {
        Arc::new(DatabaseAgentRows {
            reads: Arc::clone(&mounted.reads),
        })
    });
    let limits = mounted.state.config.sections.admission_control.limits;
    let order = limits.map_or_else(CommitOrder::default, |configured| {
        CommitOrder::with_queue_limit(configured.max_queued_requests)
    });
    AgentAdminState {
        database,
        registry: Arc::<AgentRegistry>::clone(&mounted.services.agents.registry),
        public_groups: Arc::new(mounted.groups.clone()),
        config: Arc::new(SettingsGroupWriter {
            shared: Arc::clone(shared),
            order: Arc::new(order),
        }),
        kill_switch: Arc::new(DeliveringTrigger {
            client: ServerKillSwitchClient {
                http: shared.http.clone(),
            },
        }),
        audit: Arc::<AuditEventSink>::clone(&shared.audit.sink),
        clock: Arc::clone(&shared.audit.clock),
        new_id: Arc::clone(&shared.audit.new_id),
        litellm_proxy_admin_name: Some(LITELLM_PROXY_ADMIN_NAME.to_owned()),
    }
}
