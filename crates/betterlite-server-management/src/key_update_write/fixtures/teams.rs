use super::ports::{Recording, TeamMove};
use crate::key_limit_policy::reads::{KeyLimitReadError, KeyLimitReads, KeyOwner};
use crate::key_limit_policy::request::KeyLimitRequest;
use crate::key_update_write::error::UpdateError;
use crate::key_update_write::teams::{TeamChange, TeamChecks};
use async_trait::async_trait;
use betterlite_auth::auth_prefetch::permission::lookup::PermissionError;
use betterlite_auth::auth_prefetch::permission::store::ObjectPermissionStore;
use betterlite_auth::auth_prefetch::rows::CachedProject;
use betterlite_auth::auth_team_lookup::ports::{StoreAnswer, TeamStore};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_server_base::key_fields::decode::to_object;
use betterlite_server_base::team_access::access::OrgRoles;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_base::team_access::error::TeamAccessError;
use std::collections::BTreeSet;
use std::sync::Arc;

pub(crate) struct TeamRows {
    pub(crate) row: JsonData,
    pub(crate) recording: Arc<Recording>,
}
#[async_trait]
impl TeamStore for TeamRows {
    async fn find_team(&self, team_id: &str, use_writer: bool) -> StoreAnswer<Option<JsonData>> {
        self.recording
            .calls
            .lock()
            .unwrap()
            .push(format!("team-db:{team_id}:{use_writer}"));
        Ok(Some(self.row.clone()))
    }
    async fn find_by_alias(&self, _alias: &str) -> StoreAnswer<Vec<JsonData>> {
        panic!("no alias lookup")
    }
    async fn find_access_group(&self, _id: &str, _writer: bool) -> StoreAnswer<Option<JsonData>> {
        panic!("no model access group")
    }
}
#[async_trait]
impl ObjectPermissionStore for TeamRows {
    async fn find_permission(&self, _id: &str) -> Result<Option<JsonData>, PermissionError> {
        panic!("team fixture has no permission")
    }
}
#[async_trait]
impl KeyLimitReads for Recording {
    async fn keys(
        &self,
        owner: KeyOwner<'_>,
    ) -> Result<Vec<LiteLLMVerificationToken>, KeyLimitReadError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("limit-read:{}", owner.id()));
        Ok(Vec::new())
    }
    async fn project(&self, _id: &str) -> Result<Option<CachedProject>, KeyLimitReadError> {
        panic!("bulk has no project validation")
    }
    async fn member_organizations(&self, _id: &str) -> Result<BTreeSet<String>, KeyLimitReadError> {
        panic!("bulk has no organization validation")
    }
}
#[async_trait]
impl OrgRoles for Recording {
    async fn is_org_admin(&self, _user: &str, _org: &str) -> Result<bool, TeamAccessError> {
        Ok(false)
    }
}

pub(crate) struct ObservedTeams<'deps> {
    pub(crate) native: &'deps dyn TeamChecks,
    pub(crate) recording: &'deps Recording,
    pub(crate) missing: bool,
}
#[async_trait]
impl TeamChecks for ObservedTeams<'_> {
    async fn lookup(
        &self,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamTableCachedObj>, UpdateError> {
        self.recording
            .calls
            .lock()
            .unwrap()
            .push(format!("team:{team_id}"));
        if self.missing {
            return Ok(None);
        }
        self.native.lookup(team_id).await
    }
    async fn permission(
        &self,
        caller: &TeamCaller,
        existing: &LiteLLMVerificationToken,
    ) -> Result<(), UpdateError> {
        self.recording
            .calls
            .lock()
            .unwrap()
            .push(String::from("team-permission:"));
        self.native.permission(caller, existing).await
    }
    async fn limits(
        &self,
        team: &LiteLLMTeamTableCachedObj,
        request: &KeyLimitRequest,
    ) -> Result<(), UpdateError> {
        self.recording
            .calls
            .lock()
            .unwrap()
            .push(String::from("team-limits:"));
        self.native.limits(team, request).await
    }
    async fn change(&self, request: TeamChange<'_>) -> Result<(), UpdateError> {
        let key = to_object(request.existing).unwrap();
        let destination = request.destination.team.fields.base.team_id.clone();
        let caller = request.caller.user_id.clone();
        let result = self.native.change(request).await;
        let checked = TeamMove {
            key,
            destination,
            caller,
            allowed: result.is_ok(),
        };
        self.recording.team_moves.lock().unwrap().push(checked);
        result
    }
}
