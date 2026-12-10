use std::sync::Arc;

use betterlite_db::auxiliary_repository::repository::{PrismaClient, TableError};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::config::ConfigRepository;
use betterlite_db::resource_repository::credential::CredentialsRepository;
use betterlite_db::resource_repository::model::ModelRepository;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_secrets::secret_codec::CipherSettings;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_management::access_group_models::postgres::PostgresModelGrants;
use betterlite_server_management::model_allowlist_rename::postgres::PostgresAllowlists;
use betterlite_server_management::model_block::reload::PodReload;
use betterlite_server_management::model_create::checks::NoPatchRouter;
use betterlite_server_management::model_patch::error::PatchFailure;
use betterlite_server_management::model_patch::request::PatchRequest;
use betterlite_server_management::model_patch::service::{Dependencies, patch_stored_model};
use betterlite_server_management::model_patch::store::{PostgresPatchStore, StoredRow};
use betterlite_server_management::model_team_assignment::types::{PatchSources, TeamAssignment};
use betterlite_server_management::model_write_fields::access::ModelWriteAccess;
use betterlite_server_management::model_write_fields::teams::WriterTeamRows;
use betterlite_server_management::team_models::store::PostgresTeamModels;
use chrono::Utc;

use super::ModelPatchState;
use super::audit::SinkAudit;
use super::policy::RoutePolicy;
use super::stores::{CostServiceCatalog, NoRenameCache, PostgresCredentials, PostgresRename};
use crate::config_fields::records::GENERAL_SETTINGS;
use crate::routes::model_create::{UnwiredModelCache, codec};

// The stores and policies one PATCH reads; every borrow outlives the request's own locals.
pub(super) struct Ports<'db> {
    store: PostgresPatchStore<'db>,
    settings: ConfigRepository<'db>,
    repository: ModelRepository<'db>,
    team_store: PostgresTeamModels<'db>,
    team_rows: WriterTeamRows,
    cache: UnwiredModelCache,
    credentials: PostgresCredentials<'db>,
    rename: PostgresRename<'db>,
    catalog: CostServiceCatalog<'db>,
    audit: SinkAudit,
    cipher: DbCipher,
}

impl<'db> Ports<'db> {
    #[cfg_attr(test, mutants::skip)]
    pub(super) fn new(
        state: &'db ModelPatchState,
        database: &'db Arc<PostgresStore>,
        identity: CallerIdentity,
    ) -> Self {
        let client = PrismaClient {
            writer: database.as_ref(),
            reader: database.as_ref(),
            availability: &state.availability,
        };
        let (store, repository) = row_stores(client, &state.cipher);
        let (credentials, rename) = credential_stores(client);
        Self {
            store,
            settings: ConfigRepository::new(Some(client), false),
            repository,
            team_store: PostgresTeamModels {
                store: database.as_ref(),
            },
            team_rows: WriterTeamRows {
                writer: Arc::clone(database),
            },
            cache: UnwiredModelCache,
            credentials,
            rename,
            catalog: CostServiceCatalog {
                lookup: state
                    .server
                    .cost_service
                    .service
                    .as_ref()
                    .ok()
                    .map(|service| &service.lookup),
            },
            audit: SinkAudit {
                sink: state.audit.clone(),
                spawner: Arc::clone(&state.audit_spawner),
                caller: identity,
            },
            cipher: codec(&state.cipher),
        }
    }

    #[cfg_attr(test, mutants::skip)]
    pub(super) async fn patch(
        &self,
        state: &ModelPatchState,
        caller: &TeamCaller,
        model_id: &str,
        request: &PatchRequest,
    ) -> Result<StoredRow, PatchFailure> {
        let general_settings = self
            .settings
            .get_param(GENERAL_SETTINGS)
            .await
            .map(|row| row.map(|param| param.param_value));
        let mut reload = PodReload::new(&self.repository);
        let write_access = self.write_access(state);
        let policy = self.policy(state);
        let sources = self.sources(state);
        let dependencies: Dependencies<'_, NoPatchRouter> = Dependencies {
            store: &self.store,
            store_model_in_db: state.store_model_in_db,
            general_settings: Some(&general_settings),
            config_model_ids: state.config_model_ids.as_ref(),
            teams: TeamAssignment {
                store: Some(&self.team_store),
                deployments: None,
                access: Some(state.access.as_ref()),
                cache: &self.cache,
                caller,
            },
            model_write: &write_access,
            sources,
            policy: &policy,
            member_router: None::<&NoPatchRouter>,
            rename: &self.rename,
            audit: &self.audit,
            catalog: None,
            environment: state.environment.as_deref(),
            now: Utc::now(),
        };
        patch_stored_model(model_id, request, caller, &dependencies, &mut reload).await
    }

    #[cfg_attr(test, mutants::skip)]
    fn write_access<'port>(&'port self, state: &'port ModelPatchState) -> ModelWriteAccess<'port> {
        ModelWriteAccess {
            teams: &self.team_rows,
            team_access: state.access.as_ref(),
        }
    }

    #[cfg_attr(test, mutants::skip)]
    fn policy<'port>(&'port self, state: &'port ModelPatchState) -> RoutePolicy<'port> {
        RoutePolicy {
            cipher: &self.cipher,
            registry: state.registry.as_ref(),
            credentials: &self.credentials,
        }
    }

    #[cfg_attr(test, mutants::skip)]
    fn sources<'port>(&'port self, state: &'port ModelPatchState) -> PatchSources<'port> {
        PatchSources {
            cipher: &self.cipher,
            live: &self.catalog,
            loaded: &self.catalog,
            attribution: state.server.ptu_rollup.attribution.as_ref(),
        }
    }
}

#[cfg_attr(test, mutants::skip)]
fn row_stores<'db>(
    client: PrismaClient<'db>,
    settings: &CipherSettings,
) -> (PostgresPatchStore<'db>, ModelRepository<'db>) {
    (
        PostgresPatchStore::new(
            Some(client),
            redis_config_change_publisher::<TableError>(None),
            codec(settings),
        ),
        ModelRepository::new(
            Some(client),
            redis_config_change_publisher::<TableError>(None),
            None,
            codec(settings),
        ),
    )
}

#[cfg_attr(test, mutants::skip)]
fn credential_stores(client: PrismaClient<'_>) -> (PostgresCredentials<'_>, PostgresRename<'_>) {
    (
        PostgresCredentials {
            repository: CredentialsRepository::new(
                Some(client),
                redis_config_change_publisher::<TableError>(None),
            ),
        },
        PostgresRename {
            grants: PostgresModelGrants {
                client: Some(client),
            },
            allowlists: PostgresAllowlists {
                client: Some(client),
            },
            cache: NoRenameCache,
        },
    )
}
