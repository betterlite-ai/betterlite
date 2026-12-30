pub mod access;
pub mod admission;
pub mod jwt;
mod settings;
pub mod subjects;
mod tests;
use self::access::{Access, LiveAccessibleSources, LiveServerAccess};
use self::admission::Users;
use self::jwt::Jwt;
use self::subjects::{Credentials, Documents};
use crate::app::agents::services::AgentServices;
use crate::app::mcp::core::McpCore;
use crate::state::shared::{Shared, shared_stores};
use crate::state::{ServerState, central_auth_checks::CentralPorts};
use betterlite_config::{sections::auth_backend_dispatch::AuthSwitch, types::Config};
use betterlite_db::migration_ledger::lock::LockError;
use betterlite_mcp::oauth_identity_binding::jwks::IssuerJwks;
use betterlite_secrets::secret_codec::OsNonces;
use betterlite_server_mcp::mcp::active_subjects::{ActiveSubjects, live_store::LiveSubjectStore};
use betterlite_server_mcp::mcp::bridge_prepare::BridgePrep;
use betterlite_server_mcp::mcp::credential_write::CredentialWrites;
use betterlite_server_mcp::mcp::live_admission::LiveAdmissionSettings;
use betterlite_server_mcp::mcp::request_admission::RequestAdmissionSettings;
use chrono::Utc;
use std::sync::{Arc, Weak};
use tokio::sync::OnceCell;
#[derive(Debug, thiserror::Error)]
pub enum BuildError {
    #[error("the MCP user lookup could not be initialized")]
    Users,
    #[error("the MCP key reader could not initialize its jitter")]
    Reader(#[from] LockError),
}
// The server owns the area. A strong back reference here would keep every pool alive after shutdown.
#[derive(Clone, Default)]
pub struct Gateway(Arc<OnceCell<Weak<ServerState>>>);
impl Gateway {
    pub(super) fn bind(&self, state: &Arc<ServerState>) {
        if self.0.set(Arc::downgrade(state)).is_err() {
            tracing::error!("MCP identity already bound");
        }
    }
    fn server(&self) -> Option<Arc<ServerState>> {
        let state = self.0.get().and_then(Weak::upgrade);
        if state.is_none() {
            tracing::error!("MCP server unavailable");
        }
        state
    }
    fn ports(state: &Arc<ServerState>) -> Option<Arc<CentralPorts>> {
        let slot = &state.virtual_key_auth.central_ports;
        slot.install(
            state,
            || shared_stores(&state.shared),
            &state.auth_key_lookup.tasks,
        )
    }
}
pub struct McpIdentity {
    pub gateway: Gateway,
    pub callers: Result<Arc<Callers>, BuildError>,
    pub jwks: Arc<IssuerJwks<Documents>>,
    pub credentials: Arc<Credentials>,
}
pub struct Callers {
    pub bridge: BridgePrep<LiveSubjectStore, Jwt>,
    pub writes: CredentialWrites<LiveSubjectStore, Jwt, Gateway, LiveAccessibleSources>,
    pub users: Users,
    pub live: LiveAdmissionSettings,
    pub request: RequestAdmissionSettings,
    pub server_access: Arc<LiveServerAccess>,
    pub sources: Arc<LiveAccessibleSources>,
}
impl McpIdentity {
    #[must_use]
    pub fn build(core: &McpCore, config: &Config, shared: &Shared) -> Self {
        let gateway = Gateway::default();
        let docs = Documents {
            client: shared.http.clone(),
            deadline: subjects::deadline(config),
        };
        let jwt = Jwt {
            gateway: gateway.clone(),
            configured: config.sections.auth_backend_dispatch.enable_jwt_auth,
            premium: shared.proxy_logging.premium_user(),
            database: shared.db.is_some(),
            mapping: AuthSwitch(config.sections.jwt_settings.mapping_configured()),
        };
        let callers = compose(core, config, shared, jwt);
        if let Err(error) = &callers {
            tracing::error!(%error,"MCP caller authentication unavailable");
        }
        Self {
            gateway,
            callers: callers.map(Arc::new),
            jwks: Arc::new(IssuerJwks::new(docs, Arc::new(Utc::now))),
            credentials: Arc::new(Credentials {
                stores: shared_stores(shared),
                cipher: Arc::clone(&core.decryptor),
            }),
        }
    }
}
fn compose(
    core: &McpCore,
    config: &Config,
    shared: &Shared,
    jwt: Jwt,
) -> Result<Callers, BuildError> {
    let settings = settings::load(core, config, shared);
    let services = AgentServices::new(config, shared);
    let users = Users {
        lookup: services.callers.users.ok_or(BuildError::Users)?,
        teams: services.callers.teams,
    };
    let [bridge, writes] = subjects::stores(&users, config, shared)?.map(|store| ActiveSubjects {
        clock: Arc::clone(&store.clock),
        store,
        settings: settings.active.clone(),
        secret: config.general_settings.cipher.signing_key.clone(),
        nonces: Arc::new(OsNonces),
    });
    let access = Access::build(core, config, shared, services.access_groups, &jwt.gateway);
    let sources = LiveAccessibleSources {
        access: Arc::new(access),
        users: users.clone(),
    };
    Ok(Callers {
        users,
        bridge: BridgePrep {
            subjects: bridge,
            jwt: jwt.clone(),
            settings: settings.bridge,
        },
        writes: CredentialWrites {
            subjects: writes,
            checks: jwt.gateway.clone(),
            jwt,
            servers: sources.clone(),
        },
        live: settings.live,
        request: settings.request,
        server_access: Arc::new(LiveServerAccess(sources.clone())),
        sources: Arc::new(sources),
    })
}
