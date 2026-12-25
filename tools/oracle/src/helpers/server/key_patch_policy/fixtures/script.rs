use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_server_base::key_fields::base::KeyRequestBase;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_management::key_create_caller::CreateCaller;
use betterlite_server_management::key_limit_policy::request::KeyLimitRequest;
use betterlite_server_management::key_management::error::CaughtFailure;
use betterlite_server_management::key_patch_policy::deps::PatchPolicyChecks;
use betterlite_server_management::key_regenerate::error::http_error;

use super::types::Input;

// Every collaborator the policy reads is a scripted read that records its call and can refuse.
pub(super) struct Script {
    pub(super) teams: BTreeMap<String, LiteLLMTeamTableCachedObj>,
    pub(super) orgs: BTreeMap<String, OrganizationTable>,
    pub(super) events: Mutex<Vec<String>>,
    pub(super) denies: BTreeSet<String>,
    pub(super) normalize_mcp: Option<Vec<String>>,
}

impl Script {
    pub(super) fn new(input: &Input) -> Result<Self, Box<HelperError>> {
        let mut teams = BTreeMap::new();
        for value in &input.teams {
            let team: LiteLLMTeamTableCachedObj =
                serde_json::from_value(value.clone()).or_value_error()?;
            teams.insert(team.team.fields.base.team_id.clone(), team);
        }
        let mut orgs = BTreeMap::new();
        for value in &input.orgs {
            let organization: OrganizationTable =
                serde_json::from_value(value.clone()).or_value_error()?;
            let organization_id = organization.organization_id.clone().unwrap_or_default();
            orgs.insert(organization_id, organization);
        }
        Ok(Self {
            teams,
            orgs,
            events: Mutex::new(Vec::new()),
            denies: input.denies.clone(),
            normalize_mcp: input.normalize_mcp.clone(),
        })
    }

    #[must_use]
    pub(super) fn events(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn note(&self, event: String) {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event);
    }

    pub(super) fn deny(&self, check: &str, status: u16) -> Result<(), CaughtFailure> {
        if self.denies.contains(check) {
            return Err(http_error(status, format!("{check} denied")));
        }
        Ok(())
    }
}

#[async_trait]
impl PatchPolicyChecks for Script {
    async fn fresh_team(
        &self,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamTableCachedObj>, CaughtFailure> {
        self.note(format!("team:{team_id}"));
        Ok(self.teams.get(team_id).cloned())
    }

    async fn fresh_org(
        &self,
        organization_id: &str,
    ) -> Result<Option<OrganizationTable>, CaughtFailure> {
        self.note(format!("org:{organization_id}"));
        Ok(self.orgs.get(organization_id).cloned())
    }

    async fn common_access(
        &self,
        _caller: &TeamCaller,
        _data: &KeyRequestBase,
        user_id: Option<&str>,
    ) -> Result<(), CaughtFailure> {
        self.note(format!("common_access:{}", user_id.unwrap_or("")));
        self.deny("common_access", 403)
    }

    async fn team_route(
        &self,
        _caller: &TeamCaller,
        key_team_id: Option<&str>,
    ) -> Result<(), CaughtFailure> {
        if let Some(team_id) = key_team_id {
            self.note(format!("team_route:{team_id}"));
        } else {
            self.note(String::from("team_route:"));
        }
        self.deny("team_route", 403)
    }

    async fn key_admin_access(
        &self,
        _caller: &CreateCaller,
        _team_caller: &TeamCaller,
        hashed_token: Option<&str>,
        route: &str,
    ) -> Result<(), CaughtFailure> {
        self.note(format!(
            "key_admin_access:{route}:{}",
            hashed_token.unwrap_or("")
        ));
        self.deny("key_admin_access", 403)
    }

    async fn team_key_limits(
        &self,
        team: &LiteLLMTeamTableCachedObj,
        _request: &KeyLimitRequest,
    ) -> Result<(), CaughtFailure> {
        self.note(format!("team_key_limits:{}", team.team.fields.base.team_id));
        self.deny("team_key_limits", 400)
    }

    async fn project_key_limits(
        &self,
        project_id: &str,
        _request: &KeyLimitRequest,
    ) -> Result<(), CaughtFailure> {
        self.note(format!("project_key_limits:{project_id}"));
        self.deny("project_key_limits", 400)
    }

    async fn org_key_limits(
        &self,
        organization: &OrganizationTable,
        _request: &KeyLimitRequest,
    ) -> Result<(), CaughtFailure> {
        let organization_id = organization.organization_id.clone().unwrap_or_default();
        if organization_id.is_empty() {
            self.note(String::from("org_key_limits:"));
        } else {
            self.note(format!("org_key_limits:{organization_id}"));
        }
        self.deny("org_key_limits", 400)
    }

    async fn org_assignment(
        &self,
        caller_user_id: Option<&str>,
        organization_id: &str,
    ) -> Result<(), CaughtFailure> {
        match caller_user_id {
            Some(owner) => self.note(format!("org_assignment:{owner}:{organization_id}")),
            None => self.note(format!("org_assignment::{organization_id}")),
        }
        self.deny("org_assignment", 403)
    }

    async fn end_user_budget(
        &self,
        requested: Option<&str>,
        existing: Option<&str>,
        _caller: &TeamCaller,
    ) -> Result<(), CaughtFailure> {
        self.note(format!(
            "end_user_budget:{}:{}",
            requested.unwrap_or(""),
            existing.unwrap_or("")
        ));
        self.deny("end_user_budget", 403)
    }

    async fn team_change(
        &self,
        _key: &LiteLLMVerificationToken,
        team: &LiteLLMTeamTable,
        _caller: &TeamCaller,
    ) -> Result<(), CaughtFailure> {
        self.note(format!("team_change:{}", team.fields.base.team_id));
        self.deny("team_change", 400)
    }

    fn access_groups(
        &self,
        _caller: &TeamCaller,
        team: Option<&LiteLLMTeamTableCachedObj>,
        access_group_ids: Option<&[String]>,
    ) -> Result<(), CaughtFailure> {
        let team_id = team.map_or("", |found| found.team.fields.base.team_id.as_str());
        let count = access_group_ids.map_or(0, <[String]>::len);
        self.note(format!("access_groups:{team_id}:{count}"));
        self.deny("access_groups", 403)
    }
}
