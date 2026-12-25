use async_trait::async_trait;
use betterlite_auth::auth_read::include::SelectingTable;
use betterlite_auth::auth_read::table::AuthReadError;
use betterlite_auth::membership_load::error::{MembershipLoadError, MembershipReadFailure};
use betterlite_auth::membership_load::rows::{MembershipFilter, MembershipInclude, MembershipRows};
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::repository::Repository;
use betterlite_db::postgres_store::rows::FindMany;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::resource_rows::project::ProjectTable;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::user_repository::tables::{ORGANIZATION_TABLE, PROJECT_TABLE, StoredTable};
use betterlite_db::user_repository::{RowDecodeError, StoredRepository};
use deadpool_postgres::GenericClient;

use crate::member_router_writes::dependencies::DependencyObjectRows;
use crate::member_router_writes::error::ObjectReadError;

// The same three reads must work on a writer connection and on B834's locked transaction.
pub(in crate::model_write) struct Objects<'db, Client>(pub(in crate::model_write) &'db Client);

#[async_trait]
impl<Client: GenericClient + Sync> DependencyObjectRows for Objects<'_, Client> {
    async fn team_membership(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamMembership>, MembershipLoadError> {
        let filter = [MembershipFilter {
            user_id: user_id.to_owned(),
            team_id: team_id.to_owned(),
        }];
        let table = SelectingTable {
            table: MembershipRows,
            include: Some(MembershipInclude {
                litellm_budget_table: true,
            }),
            limit: Some(1),
        };
        let repository = Repository {
            client: Some(self.0),
            table,
        };
        let query = FindMany {
            filter: Some(filter.as_slice()),
            order: None,
            skip: None,
            take: None,
        };
        let mut rows =
            repository
                .find_many(query)
                .await
                .map_err(|error| MembershipReadFailure::Table {
                    source: Box::new(AuthReadError::Repository(error)),
                })?;
        Ok(rows.pop())
    }

    async fn organization(
        &self,
        organization_id: &str,
    ) -> Result<Option<OrganizationTable>, ObjectReadError> {
        self.parent(
            ORGANIZATION_TABLE,
            organization_id,
            ObjectReadError::Organization,
        )
        .await
    }

    async fn project(&self, project_id: &str) -> Result<Option<ProjectTable>, ObjectReadError> {
        self.parent(PROJECT_TABLE, project_id, ObjectReadError::Project)
            .await
    }
}

impl<Client> Objects<'_, Client>
where
    Client: GenericClient + Sync,
{
    async fn parent<Model>(
        &self,
        table: StoredTable<Model>,
        id: &str,
        failure: fn(Box<DbError<RowDecodeError>>) -> ObjectReadError,
    ) -> Result<Option<Model>, ObjectReadError> {
        let rows = StoredRepository {
            db: Some(self.0),
            table,
        };
        rows.find_by_id(id)
            .await
            .map_err(|error| failure(Box::new(error)))
    }
}
