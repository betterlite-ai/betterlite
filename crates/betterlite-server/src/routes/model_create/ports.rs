use std::sync::Arc;

use betterlite_db::auxiliary_repository::repository::{PrismaClient, TableError};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::model::ModelRepository;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_management::model_block::reload::PodReload;
use betterlite_server_management::model_create::checks::NoMemberRouter;
use betterlite_server_management::model_create::error::CreateFailure;
use betterlite_server_management::model_create::request::CreateModelRequest;
use betterlite_server_management::model_create::service::{Dependencies, create_stored_model};
use betterlite_server_management::model_create::slack::NoSlackAlerts;
use betterlite_server_management::model_team_assignment::store::PostgresModelTable;
use betterlite_server_management::model_team_assignment::types::{
    ModelWriter, StoredDeployment, TeamAssignment,
};
use betterlite_server_management::model_write_fields::access::ModelWriteAccess;
use betterlite_server_management::model_write_fields::teams::WriterTeamRows;
use betterlite_server_management::team_models::store::PostgresTeamModels;

use super::{ModelCreateState, RouteChecks, UnwiredModelCache, codec};

// The stores and checks one /model/new call reads; every borrow outlives the request's own locals.
pub(super) struct Ports<'db> {
    table: PostgresModelTable<'db>,
    repository: ModelRepository<'db>,
    team_store: PostgresTeamModels<'db>,
    team_rows: WriterTeamRows,
    cache: UnwiredModelCache,
    checks: RouteChecks,
    alerts: NoSlackAlerts,
    writer_cipher: DbCipher,
}

impl<'db> Ports<'db> {
    #[cfg_attr(test, mutants::skip)]
    pub(super) fn new(state: &'db ModelCreateState, database: &'db Arc<PostgresStore>) -> Self {
        let client = PrismaClient {
            writer: database.as_ref(),
            reader: database.as_ref(),
            availability: &state.availability,
        };
        Self {
            table: PostgresModelTable::new(
                Some(client),
                redis_config_change_publisher::<TableError>(None),
                codec(&state.cipher),
            ),
            repository: ModelRepository::new(
                Some(client),
                redis_config_change_publisher::<TableError>(None),
                None,
                codec(&state.cipher),
            ),
            team_store: PostgresTeamModels {
                store: database.as_ref(),
            },
            team_rows: WriterTeamRows {
                writer: Arc::clone(database),
            },
            cache: UnwiredModelCache,
            checks: RouteChecks {
                cipher: codec(&state.cipher),
                limits: state.limits.clone(),
            },
            alerts: NoSlackAlerts,
            writer_cipher: codec(&state.cipher),
        }
    }

    #[cfg_attr(test, mutants::skip)]
    pub(super) async fn create(
        &self,
        state: &ModelCreateState,
        caller: &TeamCaller,
        request: &CreateModelRequest,
    ) -> Result<StoredDeployment, CreateFailure> {
        let mut reload = PodReload::new(&self.repository);
        let writer = ModelWriter {
            table: &self.table,
            slot: None,
            cipher: &self.writer_cipher,
            new_master_key: None,
            actor: caller.user_id.as_deref(),
        };
        let write_access = ModelWriteAccess {
            teams: &self.team_rows,
            team_access: state.access.as_ref(),
        };
        let teams = TeamAssignment {
            store: Some(&self.team_store),
            deployments: None,
            access: Some(state.access.as_ref()),
            cache: &self.cache,
            caller,
        };
        let dependencies: Dependencies<'_, NoMemberRouter, PostgresTeamModels<'_>> = Dependencies {
            writer: Some(writer),
            store_model_in_db: state.store_model_in_db,
            access: &write_access,
            member_router: None::<&NoMemberRouter>,
            teams,
            checks: &self.checks,
            attribution: state.attribution.as_ref(),
            catalog: None,
            environment: state.environment.as_deref(),
            alerting: &state.alerting,
            alerts: &self.alerts,
        };
        create_stored_model(request, caller, &dependencies, &mut reload).await
    }
}
