use async_trait::async_trait;
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_auth::auth_user_lookup::lookup::{UserLookup, UserLookupRequest};
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_db::user_repository::{RowDecodeError, UserRepository};

pub const ORG_ADMIN_ROLE: &str = "org_admin";

// holds_org_admin: a user with a membership in this organization whose role is exactly org_admin
#[must_use]
pub fn holds_org_admin(user: Option<&LiteLLMUserTable>, organization_id: &str) -> bool {
    user.and_then(|record| record.organization_memberships.as_ref())
        .is_some_and(|memberships| {
            memberships.iter().any(|membership| {
                membership.organization_id == organization_id
                    && membership.user_role.as_deref() == Some(ORG_ADMIN_ROLE)
            })
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OrgLookupRequest<'request> {
    pub user_id: &'request str,
    pub user_id_upsert: bool,
}

// B736's get_user_object, the user lookup PrismaOrgRoles calls
#[async_trait]
pub trait OrgUserLookup: Send + Sync {
    async fn get_user_object(
        &self,
        request: OrgLookupRequest<'_>,
    ) -> Result<Option<LiteLLMUserTable>, UserLookupError>;
}

pub struct LiveOrgUserLookup<'lookup> {
    pub lookup: &'lookup UserLookup,
}

#[async_trait]
impl OrgUserLookup for LiveOrgUserLookup<'_> {
    async fn get_user_object(
        &self,
        request: OrgLookupRequest<'_>,
    ) -> Result<Option<LiteLLMUserTable>, UserLookupError> {
        self.lookup
            .get_user_object(UserLookupRequest {
                user_id: Some(request.user_id),
                sso_user_id: None,
                user_email: None,
                user_id_upsert: request.user_id_upsert,
                check_db_only: None,
            })
            .await
    }
}

// PrismaOrgRoles.is_org_admin: the lookup never creates a missing user
pub async fn is_org_admin(
    lookup: &dyn OrgUserLookup,
    user_id: &str,
    organization_id: &str,
) -> Result<bool, UserLookupError> {
    let user = lookup
        .get_user_object(OrgLookupRequest {
            user_id,
            user_id_upsert: false,
        })
        .await?;
    Ok(holds_org_admin(user.as_ref(), organization_id))
}

// get_team_from_list: the first exact team_id match, or no team when the list is absent
#[must_use]
pub fn get_team_from_list<'list>(
    teams: Option<&'list [LiteLLMTeamTable]>,
    team_id: &str,
) -> Option<&'list LiteLLMTeamTable> {
    teams?
        .iter()
        .find(|team| team.fields.base.team_id == team_id)
}

#[derive(Debug, thiserror::Error)]
pub enum TeamIdsError {
    #[error("the database session could not be opened")]
    Session(#[source] DbError),
    #[error("the user lookup failed")]
    Lookup(#[source] DbError<RowDecodeError>),
}

// UserRepository(...).find_unique(where={"user_id": user_id})
#[async_trait]
pub trait UserTeamRow: Send + Sync {
    async fn teams_of(&self, user_id: &str) -> Result<Option<Vec<String>>, TeamIdsError>;
}

pub struct PostgresUserTeams<'store> {
    pub store: &'store PostgresStore,
}

#[async_trait]
impl UserTeamRow for PostgresUserTeams<'_> {
    async fn teams_of(&self, user_id: &str) -> Result<Option<Vec<String>>, TeamIdsError> {
        let session = self.store.session().await.map_err(TeamIdsError::Session)?;
        let repository = UserRepository {
            db: Some(&session),
            writer_db: None,
            use_writer: false,
        };
        let user = repository
            .find_by_id(user_id)
            .await
            .map_err(TeamIdsError::Lookup)?;
        Ok(user.map(|row| row.teams))
    }
}

// ast-grep-ignore: no-padded-one-line-functions - owned _fetch_user_team_ids: the row's teams or an empty list, behind the UserTeamRow seam the new-user flow and the oracle helper inject
pub async fn fetch_user_team_ids(
    lookup: &dyn UserTeamRow,
    user_id: &str,
) -> Result<Vec<String>, TeamIdsError> {
    let teams = lookup.teams_of(user_id).await?;
    Ok(teams.unwrap_or_default())
}
