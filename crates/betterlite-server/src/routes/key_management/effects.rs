use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_org_lookup::organization::OrgLookup;
use betterlite_auth::auth_org_lookup::store::DatabaseOrgStore;
use betterlite_auth::auth_prefetch::permission::store::{BoundedPermissionStore, PermissionTable};
use betterlite_auth::auth_read::table::ReadContext;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::auth_team_lookup::lookup::{
    TeamDatabase, TeamLookup, TeamRequest, TeamSource,
};
use betterlite_auth::auth_team_lookup::store::DatabaseTeamStore;
use betterlite_auth::auth_team_lookup::team::get_team_object;
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_auth::auth_user_lookup::store::DatabaseUserStore;
use betterlite_auth::resolved_key::auth::{ParentOtelSpan, UserAPIKeyAuth};
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_mcp::registry::servers::SharedRegistry;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{OsNonces, StoredCipher};
use betterlite_server_base::key_fields::request::GenerateKeyRequest;
use betterlite_server_base::key_fields::response::GenerateKeyResponse;
use betterlite_server_management::key_management::effects::KeyManagementEffects;
use betterlite_server_management::key_management::error::CaughtFailure;
use betterlite_server_management::key_management::flow::DATABASE_MESSAGE;
use tokio_util::task::TaskTracker;

use super::KeyManagementState;
use super::cache::NoCache;
use super::errors::caught_proxy;
use crate::key_create::error::KeyCreateError;
use crate::key_limit_policy::checks::{check_project_key_limits, check_team_key_limits};
use crate::key_limit_policy::reads::PostgresKeyLimitReads;
use crate::key_limit_policy::request::KeyLimitRequest;
use crate::routes::key_update::hooks::LoadedHooks;
use crate::state::ServerState;

// The production collaborators behind both generate routes: the writer pool, the key's auth, and the team, limit and creation paths.
pub(super) struct ProductionEffects<'route> {
    pub(super) state: &'route ServerState,
    pub(super) server: &'route Arc<ServerState>,
    pub(super) hooks: &'route LoadedHooks,
    pub(super) database: Option<&'route RoutedStores>,
    pub(super) auth: &'route UserAPIKeyAuth,
    pub(super) principal: &'route Principal,
    pub(super) cipher: &'route StoredCipher<OsNonces, TracingDiagnostics>,
    pub(super) registry: &'route SharedRegistry,
    pub(super) tasks: &'route TaskTracker,
}

impl<'route> ProductionEffects<'route> {
    pub(super) fn new(
        route: &'route KeyManagementState,
        hooks: &'route LoadedHooks,
        auth: &'route UserAPIKeyAuth,
        principal: &'route Principal,
        tasks: &'route TaskTracker,
    ) -> Self {
        Self {
            state: &*route.server,
            server: &route.server,
            hooks,
            database: route.database.as_ref(),
            auth,
            principal,
            cipher: &route.cipher,
            registry: &route.registry,
            tasks,
        }
    }

    fn read_context(&self) -> ReadContext {
        ReadContext {
            default_deadline_seconds: self
                .state
                .config
                .sections
                .database_failures
                .deadline_seconds,
            tracker: Arc::new(DbLookupStallTracker {
                clock: SystemClock,
                last_hit: Mutex::new(None),
            }),
            tasks: self.tasks.clone(),
        }
    }

    // get_team_object(check_db_only=True): the cache is skipped and the writer answers, with permission rows loaded on the writer too.
    fn team_lookup(&self, stores: &RoutedStores) -> TeamLookup {
        let context = self.read_context();
        let rows = DatabaseTeamStore {
            reader: stores.reader.as_ref().clone(),
            writer: stores.writer.as_ref().clone(),
            availability: Arc::clone(&stores.availability),
            default_deadline_seconds: context.default_deadline_seconds,
            tracker: Arc::clone(&context.tracker),
            tasks: context.tasks.clone(),
        };
        let permission = Arc::new(BoundedPermissionStore {
            table: Arc::new(PermissionTable {
                reader: stores.reader.as_ref().clone(),
                writer: stores.writer.as_ref().clone(),
                availability: Arc::clone(&stores.availability),
                use_writer: true,
            }),
            context,
        });
        TeamLookup {
            cache: Arc::new(NoCache),
            permission_cache: Arc::new(NoCache),
            database: Some(TeamDatabase {
                store: Arc::new(rows),
                permission_reader: Arc::<BoundedPermissionStore<PermissionTable>>::clone(
                    &permission,
                ),
                permission_writer: permission,
            }),
            provisioner: None,
            cadence: Arc::new(Cadence::new(100, Arc::new(WallClock))),
            in_memory_ttl: 0,
        }
    }

    pub(super) fn limit_reads(&self) -> Result<PostgresKeyLimitReads, CaughtFailure> {
        let Some(stores) = self.database else {
            return Err(CaughtFailure::Failure {
                class: "Exception",
                message: DATABASE_MESSAGE.to_owned(),
            });
        };
        let context = self.read_context();
        let projects = OrgLookup {
            store: Some(Arc::new(DatabaseOrgStore {
                reader: stores.reader.as_ref().clone(),
                writer: stores.writer.as_ref().clone(),
                availability: Arc::clone(&stores.availability),
                default_deadline_seconds: context.default_deadline_seconds,
                tracker: Arc::clone(&context.tracker),
                tasks: context.tasks.clone(),
            })),
            cache: Arc::new(NoCache),
            in_memory_ttl: 0.0,
        };
        let users = Arc::new(DatabaseUserStore {
            reader: stores.reader.as_ref().clone(),
            writer: stores.writer.as_ref().clone(),
            availability: Arc::clone(&stores.availability),
            default_deadline_seconds: context.default_deadline_seconds,
            tracker: context.tracker,
            tasks: context.tasks,
        });
        Ok(PostgresKeyLimitReads {
            store: stores.writer.as_ref().clone(),
            projects,
            users,
            now: timestamp(),
        })
    }
}

#[async_trait]
impl KeyManagementEffects for ProductionEffects<'_> {
    fn has_database(&self) -> bool {
        self.database.is_some()
    }

    async fn lookup_team(
        &self,
        team_id: &str,
        _parent_otel_span: Option<&ParentOtelSpan>,
    ) -> Result<LiteLLMTeamTableCachedObj, TeamLookupError> {
        let Some(stores) = self.database else {
            return Err(TeamLookupError::NoDatabase);
        };
        get_team_object(
            &self.team_lookup(stores),
            TeamRequest {
                team_id,
                source: TeamSource::Writer,
                team_id_upsert: false,
            },
        )
        .await
    }

    async fn key_limits(
        &self,
        team: Option<&LiteLLMTeamTableCachedObj>,
        project_id: Option<&str>,
        data: &GenerateKeyRequest,
    ) -> Result<(), CaughtFailure> {
        let reads = self.limit_reads()?;
        let request = KeyLimitRequest::from(data);
        if let Some(found_team) = team {
            check_team_key_limits(found_team, &request, &reads)
                .await
                .map_err(|error| CaughtFailure::from(KeyCreateError::from(error)))?;
        }
        if let Some(requested_project) = project_id {
            check_project_key_limits(requested_project, &request, &reads)
                .await
                .map_err(|error| CaughtFailure::from(KeyCreateError::from(error)))?;
        }
        Ok(())
    }

    async fn generate(
        &self,
        data: &GenerateKeyRequest,
        team: Option<&LiteLLMTeamTableCachedObj>,
        changed_by: Option<&str>,
    ) -> Result<GenerateKeyResponse, CaughtFailure> {
        super::generation::run_create(self, data, team, changed_by).await
    }

    fn handle_exception(&self, failure: CaughtFailure) -> ProxyException {
        caught_proxy(self.state, &failure)
    }
}

fn timestamp() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0_f64, |elapsed| elapsed.as_secs_f64())
}
