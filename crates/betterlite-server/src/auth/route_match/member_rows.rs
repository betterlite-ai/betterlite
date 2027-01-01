use async_trait::async_trait;
use betterlite_auth::membership_load::error::MembershipLoadError;
use betterlite_auth::team_budget_admission::sources::MembershipSource;
use betterlite_db::postgres_store::diagnostics::PoolFailure;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::resource_rows::project::ProjectTable;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::user_repository::tables::{ORGANIZATION_TABLE, PROJECT_TABLE, StoredTable};
use betterlite_db::user_repository::{RowDecodeError, StoredRepository};
use betterlite_server_management::member_router_writes::dependencies::DependencyObjectRows;
use betterlite_server_management::member_router_writes::error::ObjectReadError;

pub(super) struct Rows<'db> {
    pub memberships: &'db dyn MembershipSource,
    pub store: &'db PostgresStore,
}

#[async_trait]
impl DependencyObjectRows for Rows<'_> {
    async fn team_membership(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamMembership>, MembershipLoadError> {
        self.memberships.team_membership(user_id, team_id).await
    }

    async fn organization(
        &self,
        organization_id: &str,
    ) -> Result<Option<OrganizationTable>, ObjectReadError> {
        self.parent(ORGANIZATION_TABLE, organization_id)
            .await
            .map_err(|error| ObjectReadError::Organization(Box::new(error)))
    }

    async fn project(&self, project_id: &str) -> Result<Option<ProjectTable>, ObjectReadError> {
        self.parent(PROJECT_TABLE, project_id)
            .await
            .map_err(|error| ObjectReadError::Project(Box::new(error)))
    }
}

impl Rows<'_> {
    async fn parent<Model>(
        &self,
        table: StoredTable<Model>,
        id: &str,
    ) -> Result<Option<Model>, DbError<RowDecodeError>> {
        let pool = self.store.pool.as_ref().ok_or(DbError::NoDbConnected)?;
        let connection = pool.get().await.map_err(|driver| DbError::Pool {
            source: PoolFailure { driver },
        })?;
        let rows = StoredRepository {
            db: Some(&connection),
            table,
        };
        rows.find_by_id(id).await
    }
}
