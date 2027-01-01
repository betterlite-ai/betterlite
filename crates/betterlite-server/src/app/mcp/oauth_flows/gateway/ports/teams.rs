mod tests;
use super::{Arc, AuthFailure, ServerState};
use crate::app::agents::auth_ports::jwt_agents::RegistryJwtAgents;
use crate::state::jwt_team_authorization::{Services, backend::TeamBackend};
use async_trait::async_trait;
use betterlite_auth::{
    auth_backend_dispatch::ports::AuthBackend,
    auth_read::table::AuthReadError as Read,
    auth_team_lookup::{
        lookup::{TeamDatabase, TeamLookup},
        ports::{StoreAnswer, TeamStore, TeamStoreError},
    },
    identity_grants::records::UserQuery,
    jwt_permissions::role::role_permissions,
    jwt_provisioning::error::ProvisioningError,
};
use betterlite_db::{
    budget_permission_rows::JsonData,
    database_failures::deadline::DbLookupError as Lookup,
    database_faults::{DbError, ErrorType, native::is_native_transport_error},
    identity_rows::user::LiteLLMUserTable,
};
use betterlite_server_management::jwt_auth::{
    admin::AdminUsers, backend::Backend, settings::ClaimSettings, verification::JwtAuthentication,
};
use std::sync::{Mutex, PoisonError};
// Header selection conceals lookup failures as membership denials. Retain the original cause only for this exchange.
#[derive(Default)]
pub(super) struct Lookups {
    miss: Option<String>,
    pub(super) failure: Option<(String, String, DbError)>,
}
type Cause = Arc<Mutex<Lookups>>;
struct Reads {
    store: Arc<dyn TeamStore>,
    cause: Cause,
}
pub(super) fn database_fault(error: &TeamStoreError) -> Option<DbError> {
    let TeamStoreError::Read(read) = error else {
        return None;
    };
    let error_type = match read.as_ref() {
        Read::Lookup(Lookup::Database(fault)) => return Some(fault.clone()),
        Read::Lookup(Lookup::Deadline(_) | Lookup::Elapsed(_)) => ErrorType::Deadline,
        Read::Repository(native) if is_native_transport_error(native) => ErrorType::Connect,
        Read::Repository(_) | Read::Lookup(Lookup::Task(_)) => {
            return None;
        }
    };
    Some(DbError {
        error_type,
        message: "JWT team lookup unavailable".to_owned(),
        code: None,
        meta_code: None,
        traceback_modules: Vec::new(),
        cause: None,
    })
}
type StoreRow = StoreAnswer<Option<JsonData>>;
#[async_trait]
impl TeamStore for Reads {
    async fn find_team(&self, team_id: &str, use_writer: bool) -> StoreRow {
        let result = self.store.find_team(team_id, use_writer).await;
        let fault = result.as_ref().err().and_then(database_fault);
        let mut reads = self.cause.lock().unwrap_or_else(PoisonError::into_inner);
        // Only a missing provisional ID leads to alias resolution and an immediate required ID read.
        let alias = reads.miss.take();
        reads.failure = fault.map(|error| {
            let header = alias.unwrap_or_else(|| team_id.to_owned());
            (team_id.to_owned(), header, error)
        });
        reads.miss = matches!(result, Ok(None)).then(|| team_id.to_owned());
        result
    }
    async fn find_by_alias(&self, team_alias: &str) -> StoreAnswer<Vec<JsonData>> {
        self.store.find_by_alias(team_alias).await
    }
    async fn find_access_group(&self, access_group_id: &str, use_writer: bool) -> StoreRow {
        let store = &self.store;
        store.find_access_group(access_group_id, use_writer).await
    }
}

struct Admin(Arc<Services>);
#[async_trait]
impl AdminUsers for Admin {
    async fn admin_user(
        &self,
        user_id: Option<&str>,
        user_email: Option<&str>,
    ) -> Result<Option<LiteLLMUserTable>, Box<AuthFailure>> {
        let query = UserQuery {
            user_id: user_id.map(str::to_owned),
            sso_user_id: user_id.map(str::to_owned),
            user_email: user_email.map(str::to_owned),
            upsert: false,
        };
        match self.0.identity.identity.read_identity(&query, None).await {
            Ok(identity) => Ok(identity.user),
            Err(error) if error.proves_user_gone() => Ok(None),
            Err(error) => Err(Box::new(AuthFailure::Proxy {
                exception: ProvisioningError::Identity(error).into_proxy_exception(),
                invalid_virtual_key: false,
            })),
        }
    }
}

fn observed(shared: &Services, cause: &Cause) -> Arc<Services> {
    let lookup = &shared.lookup;
    let database = lookup.database.as_ref().map(|db| TeamDatabase {
        store: Arc::new(Reads {
            store: Arc::clone(&db.store),
            cause: Arc::clone(cause),
        }),
        permission_reader: Arc::clone(&db.permission_reader),
        permission_writer: Arc::clone(&db.permission_writer),
    });
    let teams = TeamLookup {
        database,
        cache: Arc::clone(&lookup.cache),
        permission_cache: Arc::clone(&lookup.permission_cache),
        provisioner: lookup.provisioner.clone(),
        cadence: Arc::clone(&lookup.cadence),
        in_memory_ttl: lookup.in_memory_ttl,
    };
    Arc::new(Services {
        lookup: Arc::new(teams),
        memberships: Arc::clone(&shared.memberships),
        registry: shared.registry.clone(),
        identity: Arc::clone(&shared.identity),
        models: Arc::clone(&shared.models),
        managed: Arc::clone(&shared.managed),
    })
}

pub(super) fn backend(state: &ServerState, cause: &Cause) -> Option<Arc<dyn AuthBackend>> {
    let ports = state.auth_backend_dispatch.ports();
    let slot = &state.jwt_team_authorization;
    let active = slot.services.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(services) = active.clone() else {
        return ports.backend;
    };
    drop(active);
    let team = Arc::new(TeamBackend {
        services: observed(&services, cause),
        settings: slot.settings.clone(),
        policy: slot.policy,
        max_recurse_depth: slot.max_recurse_depth,
    });
    let settings = Arc::new(state.jwt_permissions.settings.clone());
    let claims = ClaimSettings::from_config(&settings);
    let auth = JwtAuthentication {
        verifier: state.jwt_verification.verifier.clone()?,
        source: state.jwt_keys.resolver.clone()?,
        settings: claims.clone(),
        oidc_userinfo_enabled: settings.userinfo.oidc_userinfo_enabled,
    };
    let permissions = role_permissions(state.jwt_permissions.role_permissions.as_deref()).ok()?;
    Some(Arc::new(Backend {
        settings,
        claims,
        authentication: Arc::new(auth),
        agents: ports.agents,
        agent_lookup: Some(Arc::new(RegistryJwtAgents {
            registry: Arc::clone(&state.shared.agents.registry),
        })),
        team: Arc::<TeamBackend>::clone(&team),
        attach: Some(team),
        users: Some(Arc::new(Admin(services))),
        admin_identity: None,
        permissions,
        database: state.auth_backend_dispatch.database,
    }))
}
