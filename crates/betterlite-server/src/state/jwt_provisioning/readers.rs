use super::build::GatewayCache;
use async_trait::async_trait;
use betterlite_auth::auth_end_users::object::{EndUserObjectError, EndUserObjects, EndUserRequest};
use betterlite_auth::auth_end_users::postgres::DatabaseEndUsers;
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::end_user_registry::EndUserRegistry;
use betterlite_auth::identity_grants::records::{IdentityLoadError, ResolvedIdentity, UserQuery};
use betterlite_auth::identity_grants::resolver::GrantResolver;
use betterlite_auth::jwt_provisioning::objects::IdentityReader;
use betterlite_auth::jwt_provisioning::ports::EndUserRead;
use betterlite_auth::membership_load::MembershipLookup;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::postgres_store::session::PostgresStore;
use std::sync::Arc;

pub(super) struct Identity {
    pub users: Arc<UserLookup>,
    pub teams: Arc<TeamLookup>,
    pub memberships: Arc<MembershipLookup>,
}
#[async_trait]
impl IdentityReader for Identity {
    async fn read_identity(
        &self,
        query: &UserQuery,
        team_id: Option<&str>,
    ) -> Result<ResolvedIdentity, IdentityLoadError> {
        GrantResolver {
            users: self.users.as_ref(),
            teams: self.teams.as_ref(),
            memberships: self.memberships.as_ref(),
        }
        .resolve_identity(query, team_id)
        .await
    }
}

pub(super) struct EndUsers {
    pub rows: Option<Arc<DatabaseEndUsers>>,
    pub store: Option<Arc<PostgresStore>>,
    pub cache: Arc<GatewayCache>,
    pub registry: EndUserRegistry,
    pub max_budget: Option<String>,
}
#[async_trait]
impl EndUserRead for EndUsers {
    async fn get_end_user_object(
        &self,
        request: &EndUserRequest<'_>,
    ) -> Result<Option<LiteLLMEndUserTable>, EndUserObjectError> {
        let store = self
            .store
            .as_deref()
            .ok_or(EndUserObjectError::NoDatabase)?;
        EndUserObjects {
            rows: self.rows.as_deref(),
            budgets: self.rows.as_deref(),
            cache: self.cache.as_ref(),
            registry: &self.registry,
            store,
            max_end_user_budget_id: self.max_budget.as_deref(),
        }
        .get_end_user_object(request)
        .await
    }
}
