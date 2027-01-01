use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_db::auxiliary_repository::repository::{PrismaClient, TableError};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::resource_repository::config::ConfigRepository;
use betterlite_db::resource_repository::model::ModelRepository;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_secrets::secret_codec::CipherSettings;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_management::access_group_models::postgres::PostgresModelGrants;
use betterlite_server_management::member_router_writes::error::MemberRouterError;
use betterlite_server_management::model_allowlist_rename::postgres::PostgresAllowlists;
use betterlite_server_management::model_patch::error::{
    HttpDetail, HttpFailure, PatchFailure, unexpected,
};
use betterlite_server_management::model_patch::ports::StoredGeneralSettings;
use betterlite_server_management::model_patch::request::PatchRequest;
use betterlite_server_management::model_patch::service::{Dependencies, patch_stored_model};
use betterlite_server_management::model_patch::store::{PatchStore, PostgresPatchStore, StoredRow};
use betterlite_server_management::model_team_assignment::error::ModelTeamAssignmentError;
use betterlite_server_management::model_team_assignment::types::{
    PatchSources, PreparedUpdate, StoredDeployment, TeamAssignment, UpdateDeployment,
};
use betterlite_server_management::model_write_fields::access::ModelWriteAccess;
use betterlite_server_management::model_write_fields::error::Detail;
use betterlite_server_management::model_write_fields::member::{MemberRouterWrite, MemberWrite};
use betterlite_server_management::model_write_fields::teams::WriterTeamRows;
use betterlite_server_management::team_models::store::PostgresTeamModels;
use chrono::Utc;

use super::ModelPatchState;
use super::audit::SinkAudit;
use super::policy::RoutePolicy;
use super::stores::{CostServiceCatalog, NoRenameCache, PostgresCredentials, PostgresRename};
use crate::auth::route_match::member_write::{Approved, Members, Original, Submission};
use crate::config_fields::records::GENERAL_SETTINGS;
use crate::routes::model_create::reload::SyncReload;
use crate::routes::model_create::{UnwiredModelCache, codec};

// The stores and policies one PATCH reads; every borrow outlives the request's own locals.
pub(super) struct Ports<'db> {
    submission: Option<Submission<'db>>,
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
        database: &'db RoutedStores,
        identity: CallerIdentity,
        submission: Option<Submission<'db>>,
    ) -> Self {
        let client = database.client();
        let (store, repository) = row_stores(client, &state.cipher);
        let cost_service = state.server.cost_service.service.as_ref().ok();
        Self {
            submission,
            store,
            settings: ConfigRepository::new(Some(client), false),
            repository,
            team_store: PostgresTeamModels {
                store: database.writer.as_ref(),
            },
            team_rows: WriterTeamRows {
                stores: database.clone(),
            },
            cache: UnwiredModelCache,
            credentials: PostgresCredentials { client },
            rename: PostgresRename {
                grants: PostgresModelGrants {
                    client: Some(client),
                },
                allowlists: PostgresAllowlists {
                    client: Some(client),
                },
                cache: NoRenameCache,
            },
            catalog: CostServiceCatalog {
                lookup: cost_service.map(|service| &service.lookup),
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
        let general = self.general_settings().await;
        let (mut reload, before) =
            SyncReload::prepare(&state.server.shared, Some(&self.repository));
        let stores = &self.team_rows.stores;
        let input = self.submission.as_ref();
        let members = Members::bind(&state.server, stores, &self.cipher, caller, input);
        let edit = Edit {
            inputs: &members,
            store: &self.store,
            original: Mutex::new(None),
        };
        let dependencies = Dependencies {
            store: &edit,
            store_model_in_db: state.store_model_in_db,
            general_settings: Some(&general),
            config_model_ids: state.config_model_ids.as_ref(),
            teams: TeamAssignment {
                store: Some(&self.team_store),
                deployments: None,
                access: Some(state.access.as_ref()),
                cache: &self.cache,
                caller,
            },
            model_write: &self.write_access(state),
            sources: self.sources(state),
            policy: &self.policy(state),
            member_router: Some(&edit),
            rename: &self.rename,
            audit: &self.audit,
            catalog: before.as_ref(),
            environment: state.environment.as_deref(),
            now: Utc::now(),
        };
        let write = patch_stored_model(model_id, request, caller, &dependencies, &mut reload);
        let result = Box::pin(write).await;
        members
            .failure()
            .map_or(result, |cause| Err(member_failure(&cause)))
    }

    async fn general_settings(&self) -> StoredGeneralSettings {
        self.settings
            .get_param(GENERAL_SETTINGS)
            .await
            .map(|row| row.map(|param| param.param_value))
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

fn member_failure(error: &MemberRouterError) -> PatchFailure {
    let Some(refusal) = error.rejection() else {
        return unexpected(error);
    };
    let detail = match refusal.detail {
        Detail::Message(message) => HttpDetail::Message(message),
        Detail::Error(message) => HttpDetail::Error(message),
        Detail::Proxy(exception) => return PatchFailure::Proxy(exception),
    };
    PatchFailure::Http(HttpFailure {
        status: refusal.status,
        detail,
    })
}

// B835 passes only the deployment to the authorization hook. Keep its original creator and revision from the same read.
struct Edit<'request> {
    inputs: &'request Members<'request>,
    store: &'request dyn PatchStore,
    original: Mutex<Option<Original>>,
}

#[async_trait]
impl PatchStore for Edit<'_> {
    fn connected(&self) -> bool {
        self.store.connected()
    }

    async fn read(&self, model_id: &str) -> Result<Option<StoredRow>, ModelTeamAssignmentError> {
        let row = self.store.read(model_id).await?;
        if let Some(stored) = &row {
            *self.original.lock().unwrap_or_else(PoisonError::into_inner) = Some(Original {
                model_id: stored.deployment.model_id.clone(),
                dump: stored.dump.clone(),
            });
        }
        Ok(row)
    }

    async fn update(
        &self,
        model_id: &str,
        update: &PreparedUpdate,
        updated_by: &str,
        updated_at: &str,
    ) -> Result<StoredRow, ModelTeamAssignmentError> {
        self.store
            .update(model_id, update, updated_by, updated_at)
            .await
    }
}

#[async_trait]
impl<'request> MemberRouterWrite for Edit<'request> {
    type Patch = UpdateDeployment;
    type Stored = StoredDeployment;
    type Grant = Approved<'request>;
    type Refusal = Arc<MemberRouterError>;

    async fn authorize(
        &self,
        caller: &TeamCaller,
        team: &LiteLLMTeamTable,
        _write: MemberWrite<'_, Self::Patch, Self::Stored>,
    ) -> Result<Self::Grant, Self::Refusal> {
        let original = self
            .original
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .ok_or_else(|| Arc::new(MemberRouterError::NotOwner))?;
        self.inputs.approve(caller, team, Some(original)).await
    }
}
