use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::agent_access_groups::ceiling::AgentAccessGroupCeiling;
use betterlite_auth::agent_access_groups::error::AccessGroupsError;
use betterlite_auth::agent_caller::error::AgentCallerError;
use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::auth_common_checks::context::{
    RequestMetadataPort, ResourceGrantPort, RouteGate, RouteRequest, TeamOrganizationFailure,
    TeamOrganizationPort, TraceIdPort,
};
use betterlite_auth::auth_end_users::defaults::MemberBudgetError;
use betterlite_auth::auth_key_budgets::spend::{SpendReadError, SpendReader};
use betterlite_auth::auth_model_grants::access_source::AgentAccessSource;
use betterlite_auth::auth_prefetch::permission::lookup::ObjectPermissionCache;
use betterlite_auth::auth_prefetch::permission::store::ObjectPermissionStore;
use betterlite_auth::auth_request_models::catalog::{
    ManagedIdDecoders, ManagedIdError, ManagedIdFamily, ModelCatalog,
};
use betterlite_auth::auth_resource_grants::vector_store::VectorStoreCheckError;
use betterlite_auth::auth_team_lookup::lookup::{TeamDatabase, TeamLookup};
use betterlite_auth::auth_team_lookup::ports::{TeamCache, TeamStore};
use betterlite_auth::auth_user_lookup::cadence::{Cadence, CadenceClock};
use betterlite_auth::budget_primitives::window_start::DurationParser;
use betterlite_auth::current_spend::SpendQuery;
use betterlite_auth::membership_load::error::MembershipLoadError;
use betterlite_auth::model_grant_intersection::sources::{ServingFailure, ServingGroups};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::team_budget_admission::sources::{DefaultBudgetSource, MembershipSource};
use betterlite_db::budget_permission_rows::LiteLLMBudgetTable;
use betterlite_db::identity_rows::Payload;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::resource_rows::access_group::AccessGroupTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::model_registration::JsonObject;
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use rust_decimal::Decimal;

pub(crate) struct Environment {
    pub(crate) membership: Option<LiteLLMTeamMembership>,
    pub(crate) access_group: Option<AccessGroupTable>,
}

pub(crate) fn lookup(environment: &Arc<Environment>) -> TeamLookup {
    let cache: Arc<dyn TeamCache> = Arc::clone(environment);
    let permission_cache: Arc<dyn ObjectPermissionCache> = Arc::clone(environment);
    let clock: Arc<dyn CadenceClock> = Arc::clone(environment);
    let store: Arc<dyn TeamStore> = Arc::clone(environment);
    let permission_reader: Arc<dyn ObjectPermissionStore> = Arc::clone(environment);
    let permission_writer: Arc<dyn ObjectPermissionStore> = Arc::clone(environment);
    TeamLookup {
        cache,
        permission_cache,
        database: Some(TeamDatabase {
            store,
            permission_reader,
            permission_writer,
        }),
        provisioner: None,
        cadence: Arc::new(Cadence::new(8, clock)),
        in_memory_ttl: 60,
    }
}

// no managed resource id decodes, so every model stays the body's own name
#[derive(Debug)]
pub(crate) struct NoDecoders;

impl ManagedIdDecoders for NoDecoders {
    fn decode_family(
        &self,
        _family: ManagedIdFamily,
        _resource_id: &str,
        _catalog: Option<&dyn ModelCatalog>,
        _candidates: &mut Vec<String>,
    ) -> Result<(), ManagedIdError> {
        Ok(())
    }
}

#[async_trait]
impl MembershipSource for Environment {
    async fn team_membership(
        &self,
        _user_id: &str,
        _team_id: &str,
    ) -> Result<Option<LiteLLMTeamMembership>, MembershipLoadError> {
        Ok(self.membership.clone())
    }
}

#[async_trait]
impl DefaultBudgetSource for Environment {
    async fn team_member_default(
        &self,
        _budget_id: &str,
    ) -> Result<Option<LiteLLMBudgetTable>, MemberBudgetError> {
        Ok(None)
    }
}

#[async_trait]
impl SpendReader for Environment {
    async fn read_spend(&self, _query: &SpendQuery<'_>) -> Result<Decimal, SpendReadError> {
        Ok(Decimal::TEN)
    }
}

impl DurationParser for Environment {
    fn seconds(&self, _spec: &str, _now: DateTime<Utc>) -> Option<i64> {
        None
    }
}

impl RequestMetadataPort for Environment {
    fn pre_seed_metadata(&self, _body: &mut JsonObject, _route: &str) {}

    fn apply_key_tags(&self, _body: &mut JsonObject, _key_metadata: &Payload) {}

    fn tags(&self, _body: &JsonObject) -> Vec<String> {
        Vec::new()
    }
}

impl TraceIdPort for Environment {
    fn chain_id(&self, _headers: &IndexMap<String, String>) -> Option<String> {
        None
    }
}

impl RouteGate for Environment {
    fn check(&self, _request: &RouteRequest<'_>) -> Result<bool, Box<ProxyException>> {
        Ok(true)
    }
}

#[async_trait]
impl TeamOrganizationPort for Environment {
    async fn team_organization_id(
        &self,
        _team_id: &str,
    ) -> Result<Option<String>, TeamOrganizationFailure> {
        Ok(None)
    }
}

#[async_trait]
impl ResourceGrantPort for Environment {
    async fn check_vector_stores(
        &self,
        _body: &JsonObject,
        _token: Option<&UserAPIKeyAuth>,
        _team: Option<&LiteLLMTeamTable>,
    ) -> Result<(), VectorStoreCheckError> {
        Ok(())
    }
}

#[async_trait]
impl ServingGroups for Environment {
    async fn groups_for(
        &self,
        _model: &str,
        _team_id: Option<&str>,
    ) -> Result<BTreeSet<String>, ServingFailure> {
        Ok(BTreeSet::new())
    }
}

#[async_trait]
impl AgentAccessSource for Environment {
    fn managed_policy(&self, _auth: Option<&UserAPIKeyAuth>) -> Option<AgentResponse> {
        None
    }

    async fn managed_ceilings(
        &self,
        _policy: &AgentResponse,
    ) -> Result<Vec<AgentAccessGroupCeiling>, AccessGroupsError> {
        Ok(Vec::new())
    }

    async fn unmanaged_ceiling(
        &self,
        _agent_id: &str,
    ) -> Result<Option<AgentAccessGroupCeiling>, AccessGroupsError> {
        Ok(None)
    }

    async fn caller_auth(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> Result<Option<UserAPIKeyAuth>, AgentCallerError> {
        Ok(None)
    }

    async fn caller_team(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> Result<Option<LiteLLMTeamTableCachedObj>, AgentCallerError> {
        Ok(None)
    }

    async fn caller_user(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> Result<Option<LiteLLMUserTable>, AgentCallerError> {
        Ok(None)
    }
}
