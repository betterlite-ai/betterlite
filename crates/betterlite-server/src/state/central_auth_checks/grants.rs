use std::collections::BTreeSet;
use std::error::Error;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_common_checks::context::{TeamOrganizationFailure, TeamOrganizationPort};
use betterlite_auth::auth_org_lookup::error::OrgLookupError;
use betterlite_auth::auth_org_lookup::organization::{OrgId, OrgLookup, get_org_object};
use betterlite_auth::auth_org_lookup::project::get_project_object;
use betterlite_auth::auth_prefetch::rows::CachedProject;
use betterlite_auth::auth_tag_budgets::cache::TagBudgetCache;
use betterlite_auth::auth_tag_budgets::registry::{RegistryKind, load_registry};
use betterlite_auth::auth_tag_budgets::rows::{BudgetRows, ModelAccessGroupBudgetRow};
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::auth_team_lookup::lookup::{TeamLookup, TeamRequest, TeamSource};
use betterlite_auth::auth_team_lookup::team::get_team_object;
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_auth::auth_user_lookup::lookup::{UserLookup, UserLookupRequest};
use betterlite_auth::end_user_registry::errors::RegistryError;
use betterlite_auth::membership_load::error::MembershipLoadError;
use betterlite_auth::model_grant_intersection::sources::{
    GrantSources, ServingFailure, ServingGroups,
};
use betterlite_auth::team_budget_admission::sources::MembershipSource;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;

use crate::router_views::RouterViews;

// B885's six reads over the shared team, user and org lookups, the membership load and the group registry
pub(super) struct GrantReads {
    pub(super) team_lookup: Arc<TeamLookup>,
    pub(super) users: Arc<UserLookup>,
    pub(super) org: Arc<OrgLookup>,
    pub(super) memberships: Option<Arc<dyn MembershipSource>>,
    pub(super) cache: Arc<dyn TagBudgetCache>,
    pub(super) groups: Arc<dyn BudgetRows<ModelAccessGroupBudgetRow>>,
}
#[async_trait]
impl GrantSources for GrantReads {
    async fn team_object(
        &self,
        team_id: &str,
    ) -> Result<LiteLLMTeamTableCachedObj, TeamLookupError> {
        get_team_object(
            &self.team_lookup,
            TeamRequest {
                team_id,
                source: TeamSource::CacheThenDatabase,
                team_id_upsert: false,
            },
        )
        .await
    }

    async fn user_object(
        &self,
        user_id: &str,
    ) -> Result<Option<LiteLLMUserTable>, UserLookupError> {
        self.users
            .get_user_object(UserLookupRequest {
                user_id: Some(user_id),
                sso_user_id: None,
                user_email: None,
                user_id_upsert: false,
                check_db_only: None,
            })
            .await
    }

    async fn project_object(
        &self,
        project_id: &str,
        now: f64,
    ) -> Result<Option<CachedProject>, OrgLookupError> {
        get_project_object(&self.org, project_id, now).await
    }

    async fn organization(
        &self,
        org_id: &str,
    ) -> Result<Option<OrganizationTable>, OrgLookupError> {
        get_org_object(&self.org, OrgId::Text(org_id.to_owned()), true).await
    }

    async fn membership(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamMembership>, MembershipLoadError> {
        let Some(memberships) = self.memberships.as_ref() else {
            return Err(MembershipLoadError::NoDatabase);
        };
        memberships.team_membership(user_id, team_id).await
    }

    async fn budget_groups(&self) -> Result<Option<BTreeSet<String>>, RegistryError> {
        load_registry(
            RegistryKind::Group,
            self.cache.as_ref(),
            self.groups.as_ref(),
        )
        .await
    }
}

// _fetch_team_org_id: get_team_object, then the team's organization; an HTTPException-shaped failure is caught
pub(super) struct TeamOrganizations {
    pub(super) lookup: Arc<TeamLookup>,
}
#[async_trait]
impl TeamOrganizationPort for TeamOrganizations {
    async fn team_organization_id(
        &self,
        team_id: &str,
    ) -> Result<Option<String>, TeamOrganizationFailure> {
        let request = TeamRequest {
            team_id,
            source: TeamSource::CacheThenDatabase,
            team_id_upsert: false,
        };
        match get_team_object(&self.lookup, request).await {
            Ok(team) => Ok(team.team.fields.base.organization_id),
            Err(error) if error.http().is_some() => Err(TeamOrganizationFailure::Http),
            Err(error) => Err(TeamOrganizationFailure::Other(error.to_string())),
        }
    }
}

// Router.get_model_access_groups(model, team_id): the group names that serve the request
pub(super) struct RouterServing {
    pub(super) views: Arc<Mutex<Option<Arc<RouterViews>>>>,
}
#[async_trait]
impl ServingGroups for RouterServing {
    async fn groups_for(
        &self,
        model: &str,
        team_id: Option<&str>,
    ) -> Result<BTreeSet<String>, ServingFailure> {
        let views = self
            .views
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let Some(router) = views.as_ref().and_then(|held| held.current()) else {
            return Ok(BTreeSet::new());
        };
        let snapshot = router.router.catalog_snapshot();
        let indexes = router.router.indexes_snapshot();
        let queries = router.router.catalog_queries(&snapshot, &indexes);
        let groups = queries
            .access_groups
            .get_model_access_groups(&queries.lookup, Some(model), None, team_id)
            .map_err(|error| ServingFailure::from(Box::<dyn Error + Send + Sync>::from(error)))?;
        Ok(groups.into_keys().collect())
    }
}
