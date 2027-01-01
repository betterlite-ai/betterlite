use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_management::member_router_writes::error::MemberRouterError;
use betterlite_server_management::model_create::error::{CreateFailure, WRITE_FAILED};
use betterlite_server_management::model_create::request::CreateModelRequest;
use betterlite_server_management::model_create::service::{Dependencies, create_stored_model};
use betterlite_server_management::model_create::slack::NoSlackAlerts;
use betterlite_server_management::model_team_assignment::store::PostgresModelTable;
use betterlite_server_management::model_team_assignment::types::{
    ModelWriter, StoredDeployment, TeamAssignment,
};
use betterlite_server_management::model_write_fields::access::ModelWriteAccess;
use betterlite_server_management::model_write_fields::error::Detail;
use betterlite_server_management::model_write_fields::fields::ModelPatch;
use betterlite_server_management::model_write_fields::member::{MemberRouterWrite, MemberWrite};
use betterlite_server_management::model_write_fields::teams::WriterTeamRows;
use betterlite_server_management::team_models::store::PostgresTeamModels;

use super::reload::SyncReload;
use super::{ModelCreateState, RouteChecks, UnwiredModelCache, codec};
use crate::auth::route_match::member_write::{Approved, Members, Stage, Submission};

// The stores and checks one /model/new call reads; every borrow outlives the request's own locals.
pub(super) struct Ports<'db> {
    submission: Option<Submission<'db>>,
    table: PostgresModelTable<'db>,
    team_store: PostgresTeamModels<'db>,
    team_rows: WriterTeamRows,
    cache: UnwiredModelCache,
    checks: RouteChecks,
    alerts: NoSlackAlerts,
    writer_cipher: DbCipher,
}

impl<'db> Ports<'db> {
    #[cfg_attr(test, mutants::skip)]
    pub(super) fn new(
        state: &'db ModelCreateState,
        database: &'db RoutedStores,
        submission: Option<Submission<'db>>,
    ) -> Self {
        let client = database.client();
        Self {
            submission,
            table: PostgresModelTable::new(
                Some(client),
                redis_config_change_publisher::<TableError>(None),
                codec(&state.cipher),
            ),
            team_store: PostgresTeamModels {
                store: database.writer.as_ref(),
            },
            team_rows: WriterTeamRows {
                stores: database.clone(),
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
        let (mut reload, before) = SyncReload::prepare(&state.server.shared, None);
        let cipher = &self.writer_cipher;
        let stores = &self.team_rows.stores;
        let members = Members::bind(&state.server, stores, cipher, caller, self.submission);
        let create = Create(&members);
        let dependencies = Dependencies {
            writer: Some(ModelWriter {
                table: &self.table,
                slot: None,
                cipher,
                new_master_key: None,
                actor: caller.user_id.as_deref(),
            }),
            store_model_in_db: state.store_model_in_db,
            access: &ModelWriteAccess {
                teams: &self.team_rows,
                team_access: state.access.as_ref(),
            },
            member_router: Some(&create),
            teams: TeamAssignment {
                store: Some(&self.team_store),
                deployments: None,
                access: Some(state.access.as_ref()),
                cache: &self.cache,
                caller,
            },
            checks: &self.checks,
            attribution: state.attribution.as_ref(),
            catalog: before.as_ref(),
            environment: state.environment.as_deref(),
            alerting: &state.alerting,
            alerts: &self.alerts,
        };
        let write = create_stored_model(request, caller, &dependencies, &mut reload);
        let result = Box::pin(write).await;
        members.failure().map_or(result, |failure| {
            Err(member_failure(failure.stage, &failure.cause))
        })
    }
}

fn member_failure(stage: Stage, error: &MemberRouterError) -> CreateFailure {
    let proxy = match error.rejection() {
        Some(refusal) => match refusal.detail {
            Detail::Message(message) | Detail::Error(message) => {
                return CreateFailure::http(i64::from(refusal.status.as_u16()), message);
            }
            Detail::Proxy(exception) => Some(exception),
        },
        None => None,
    };
    // Only HTTP exceptions escape LiteLLM's database write handler unchanged.
    match (stage, proxy) {
        (Stage::Initial, Some(exception)) => CreateFailure { exception },
        (Stage::Initial, None) => {
            CreateFailure::http(400, format!("Authentication Error, {error}"))
        }
        (Stage::Locked, _) => CreateFailure::http(500, WRITE_FAILED.to_owned()),
    }
}

struct Create<'request>(&'request Members<'request>);

#[async_trait]
impl<'request> MemberRouterWrite for Create<'request> {
    type Patch = ModelPatch;
    type Stored = DeploymentSpec;
    type Grant = Approved<'request>;
    type Refusal = Arc<MemberRouterError>;

    async fn authorize(
        &self,
        caller: &TeamCaller,
        team: &LiteLLMTeamTable,
        _write: MemberWrite<'_, Self::Patch, Self::Stored>,
    ) -> Result<Self::Grant, Self::Refusal> {
        self.0.approve(caller, team, None).await
    }
}
