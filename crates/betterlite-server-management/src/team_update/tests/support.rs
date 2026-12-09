use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::member::Member;
use betterlite_db::team_rows::team::{LiteLLMTeamTable, TeamBase};
use betterlite_server_base::team_access::access::TeamRole;
use betterlite_server_base::team_access::caller::TeamCaller;
use chrono::{DateTime, Utc};

use super::harness::Harness;
use crate::team_limits::guard::MaxBudgetGuard;
use crate::team_member_budgets::input::{MemberBudgetLimits, TEAM_MEMBER_BUDGET_ID};
use crate::team_member_budgets::pure::clean_team_member_fields;
use crate::team_request_contracts::update::UpdateTeamRequest;
use crate::team_update::effects::{
    MemberBudgetWrite, MetadataValidation, TeamUpdateAudit, TeamUpdateEffects,
};
use crate::team_update::error::TeamUpdateError;
use crate::team_update::execute::{TeamUpdateCaller, TeamUpdateResponse, update_team};

pub(crate) const TEAM: &str = r#"{
    "team_id": "team-1",
    "team_alias": "Team One",
    "organization_id": "org-1",
    "max_budget": 100,
    "soft_budget": 50,
    "metadata": {"owner": "alice", "team_member_budget_id": "budget-old"},
    "model_max_budget": {"gpt-4": {"max_budget": 10, "budget_duration": "1d"}},
    "model_id": 7,
    "members_with_roles": [{"user_id": "alice", "role": "user"}],
    "object_permission_id": "perm-old"
}"#;

pub(crate) fn json(text: &str) -> JsonData {
    serde_json::from_str(text).expect("the fixture is JSON")
}

pub(crate) fn team(text: &str) -> LiteLLMTeamTable {
    serde_json::from_str(text).expect("the fixture is a team row")
}

pub(crate) fn principal(admin: bool) -> Principal {
    let text = if admin {
        r#"{"principal_type":"human","subject":"admin","roles":["platform_admin"],"auth_method":"api_key"}"#
    } else {
        r#"{"principal_type":"human","subject":"caller","roles":[],"auth_method":"api_key"}"#
    };
    serde_json::from_str(text).expect("a principal")
}

pub(crate) fn auth(fields: &[(&str, &str)]) -> UserAPIKeyAuth {
    let input: BTreeMap<String, JsonData> = fields
        .iter()
        .map(|(name, value)| ((*name).to_owned(), JsonData::String((*value).to_owned())))
        .collect();
    UserAPIKeyAuth::construct(AuthInput::Dict(input)).expect("the auth fields")
}

pub(crate) fn proxy_admin_auth() -> UserAPIKeyAuth {
    auth(&[
        ("user_id", "admin"),
        ("user_role", "proxy_admin"),
        ("token", "sk-admin"),
    ])
}

pub(crate) fn member_auth(user_id: &str) -> UserAPIKeyAuth {
    auth(&[("user_id", user_id), ("token", "sk-user")])
}

// The behavior switches a test sets on the fake; an absent flag is the fake's default behavior.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum FakeFlag {
    NoDatabase,
    DestinationAdmin,
    DenyMcp,
    EmptyRow,
    Seal,
    CipherFails,
}

// A value an effect received: still `Unset` until it runs, then the argument, null included.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Recorded<T> {
    Unset,
    Captured(Option<T>),
}

#[derive(Clone)]
pub(crate) struct Records {
    pub calls: Vec<String>,
    pub written: Option<BTreeMap<String, JsonData>>,
    pub guard: Recorded<MaxBudgetGuard>,
    pub validated_metadata: Option<JsonData>,
    pub validated_existing_metadata: Recorded<JsonData>,
    pub validated_user_id: Recorded<String>,
    pub validated_user_email: Recorded<String>,
    pub validated_user_role: Recorded<String>,
    pub guarded_servers: Recorded<Vec<String>>,
    pub guarded_existing_id: Recorded<String>,
    pub guarded_is_admin: Option<bool>,
    pub aliases: Recorded<BTreeMap<String, JsonData>>,
    pub aliases_model_id: Recorded<i64>,
    pub org_limits: Option<String>,
    pub moves: Vec<String>,
    pub model_authority: Recorded<BTreeMap<String, JsonData>>,
    pub backfilled: Option<(String, Vec<String>, String)>,
    pub evicted: Option<(String, Vec<String>)>,
    pub refreshed: Option<String>,
    pub audits: Vec<(String, String, String, Option<String>)>,
    pub member_limits: Option<MemberBudgetLimits>,
    pub supplied: Option<BTreeSet<String>>,
    pub written_now: Option<DateTime<Utc>>,
    pub encrypted: Vec<JsonData>,
}

// The derive would demand T: Default from every recorded value, which the recorded types lack.
impl Default for Records {
    fn default() -> Self {
        Self {
            calls: Vec::new(),
            written: None,
            guard: Recorded::Unset,
            validated_metadata: None,
            validated_existing_metadata: Recorded::Unset,
            validated_user_id: Recorded::Unset,
            validated_user_email: Recorded::Unset,
            validated_user_role: Recorded::Unset,
            guarded_servers: Recorded::Unset,
            guarded_existing_id: Recorded::Unset,
            guarded_is_admin: None,
            aliases: Recorded::Unset,
            aliases_model_id: Recorded::Unset,
            org_limits: None,
            moves: Vec::new(),
            model_authority: Recorded::Unset,
            backfilled: None,
            evicted: None,
            refreshed: None,
            audits: Vec::new(),
            member_limits: None,
            supplied: None,
            written_now: None,
            encrypted: Vec::new(),
        }
    }
}

pub(crate) struct Fake {
    pub flags: BTreeSet<FakeFlag>,
    pub team: Option<LiteLLMTeamTable>,
    pub role: Option<TeamRole>,
    pub budget_id: Option<String>,
    pub model_id: Option<i64>,
    pub row: Option<LiteLLMTeamTable>,
    pub failures: BTreeSet<&'static str>,
    pub records: Mutex<Records>,
}

impl Fake {
    pub(crate) fn new() -> Self {
        Self {
            flags: BTreeSet::new(),
            team: Some(team(TEAM)),
            role: Some(TeamRole::ProxyAdmin),
            budget_id: None,
            model_id: None,
            row: None,
            failures: BTreeSet::new(),
            records: Mutex::new(Records::default()),
        }
    }

    pub(crate) fn failing(mut self, method: &'static str) -> Self {
        self.failures.insert(method);
        self
    }

    pub(crate) fn without_team(mut self) -> Self {
        self.team = None;
        self
    }

    pub(crate) fn failure(&self, method: &'static str) -> Option<TeamUpdateError> {
        self.failures
            .contains(method)
            .then(|| TeamUpdateError::plain(&format!("{method} failed in the test")))
    }

    pub(crate) fn record(&self, call: &str) {
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .calls
            .push(call.to_owned());
    }

    pub(crate) fn records(&self) -> Records {
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

// The cipher stand-in: `seal` prefixes each callback variable, and a failing cipher leaves the plaintext.
fn seal(value: &mut JsonData) {
    match value {
        JsonData::Array(items) => {
            for item in items {
                seal(item);
            }
        }
        JsonData::Object(fields) => {
            if let Some(JsonData::Object(vars)) = fields.get_mut("callback_vars") {
                for variable in vars.values_mut() {
                    seal_callback_var(variable);
                }
            }
            for field in fields.values_mut() {
                seal(field);
            }
        }
        JsonData::Null | JsonData::Bool(_) | JsonData::Number(_) | JsonData::String(_) => {}
    }
}

fn seal_callback_var(variable: &mut JsonData) {
    let JsonData::String(text) = variable else {
        return;
    };
    if text.starts_with("sealed:") {
        return;
    }
    *variable = JsonData::String(format!("sealed:{text}"));
}

#[async_trait]
impl TeamUpdateEffects for Fake {
    fn database_connected(&self) -> bool {
        self.record("database_connected");
        !self.flags.contains(&FakeFlag::NoDatabase)
    }

    async fn find_team(&self, _team_id: &str) -> Result<Option<LiteLLMTeamTable>, TeamUpdateError> {
        self.record("find_team");
        if let Some(error) = self.failure("find_team") {
            return Err(error);
        }
        Ok(self.team.clone())
    }

    async fn strongest_role(
        &self,
        _caller: &TeamCaller,
        _team: &TeamBase<String>,
    ) -> Result<Option<TeamRole>, TeamUpdateError> {
        self.record("strongest_role");
        if let Some(error) = self.failure("strongest_role") {
            return Err(error);
        }
        Ok(self.role)
    }

    async fn validate_router_weights(
        &self,
        _router_settings: &BTreeMap<String, JsonData>,
        _team_id: &str,
    ) -> Result<(), TeamUpdateError> {
        self.record("validate_router_weights");
        self.failure("validate_router_weights").map_or(Ok(()), Err)
    }

    async fn validate_metadata(
        &self,
        request: MetadataValidation<'_>,
    ) -> Result<(), TeamUpdateError> {
        self.record("validate_metadata");
        if let Some(error) = self.failure("validate_metadata") {
            return Err(error);
        }
        let mut records = self.records.lock().unwrap_or_else(PoisonError::into_inner);
        records.validated_metadata = Some(request.metadata.clone());
        records.validated_existing_metadata =
            Recorded::Captured(request.existing_metadata.cloned());
        records.validated_user_id = Recorded::Captured(request.user_id.map(str::to_owned));
        records.validated_user_email = Recorded::Captured(request.user_email.map(str::to_owned));
        records.validated_user_role = Recorded::Captured(request.user_role.map(str::to_owned));
        drop(records);
        Ok(())
    }

    async fn destination_org_admin(
        &self,
        _user_id: &str,
        _organization_id: &str,
    ) -> Result<bool, TeamUpdateError> {
        self.record("destination_org_admin");
        self.failure("destination_org_admin")
            .map_or_else(|| Ok(self.flags.contains(&FakeFlag::DestinationAdmin)), Err)
    }

    async fn validate_organization_move(
        &self,
        organization_id: &str,
        _existing: &LiteLLMTeamTable,
        _user_role: Option<UserRole>,
    ) -> Result<(), TeamUpdateError> {
        self.record("validate_organization_move");
        if let Some(error) = self.failure("validate_organization_move") {
            return Err(error);
        }
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .moves
            .push(organization_id.to_owned());
        Ok(())
    }

    async fn check_org_limits(
        &self,
        organization_id: &str,
        _request: &UpdateTeamRequest,
    ) -> Result<(), TeamUpdateError> {
        self.record("check_org_limits");
        if let Some(error) = self.failure("check_org_limits") {
            return Err(error);
        }
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .org_limits = Some(organization_id.to_owned());
        Ok(())
    }

    async fn model_budget_ceiling(
        &self,
        _request: &UpdateTeamRequest,
        existing_model_max_budget: Option<&BTreeMap<String, JsonData>>,
        _caller: &TeamCaller,
    ) -> Result<(), TeamUpdateError> {
        self.record("model_budget_ceiling");
        if let Some(error) = self.failure("model_budget_ceiling") {
            return Err(error);
        }
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .model_authority = Recorded::Captured(existing_model_max_budget.cloned());
        Ok(())
    }

    async fn upsert_member_budget(
        &self,
        write: MemberBudgetWrite<'_>,
        limits: &MemberBudgetLimits,
    ) -> Result<(), TeamUpdateError> {
        self.record("upsert_member_budget");
        if let Some(error) = self.failure("upsert_member_budget") {
            return Err(error);
        }
        if let Some(budget_id) = self.budget_id.as_ref() {
            let JsonData::Object(metadata) = write
                .updated_kv
                .entry("metadata".to_owned())
                .or_insert_with(|| JsonData::Object(BTreeMap::new()))
            else {
                return Err(TeamUpdateError::plain("metadata is not an object"));
            };
            metadata.insert(
                TEAM_MEMBER_BUDGET_ID.to_owned(),
                JsonData::String(budget_id.clone()),
            );
        }
        clean_team_member_fields(write.updated_kv);
        let mut records = self.records.lock().unwrap_or_else(PoisonError::into_inner);
        records.member_limits = Some(limits.clone());
        records.supplied = Some(write.supplied.clone());
        drop(records);
        Ok(())
    }

    async fn clear_member_budget(
        &self,
        write: MemberBudgetWrite<'_>,
    ) -> Result<(), TeamUpdateError> {
        self.record("clear_member_budget");
        if let Some(error) = self.failure("clear_member_budget") {
            return Err(error);
        }
        clean_team_member_fields(write.updated_kv);
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .supplied = Some(write.supplied.clone());
        Ok(())
    }

    async fn backfill_member_budgets(
        &self,
        team_id: &str,
        roster: &[Member],
        budget_id: &str,
    ) -> Result<(), TeamUpdateError> {
        self.record("backfill_member_budgets");
        if let Some(error) = self.failure("backfill_member_budgets") {
            return Err(error);
        }
        let user_ids = roster
            .iter()
            .filter_map(|member| member.base.user_id.clone())
            .collect();
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .backfilled = Some((team_id.to_owned(), user_ids, budget_id.to_owned()));
        Ok(())
    }

    async fn evict_member_caches(
        &self,
        team_id: &str,
        user_ids: &[String],
    ) -> Result<(), TeamUpdateError> {
        self.record("evict_member_caches");
        if let Some(error) = self.failure("evict_member_caches") {
            return Err(error);
        }
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .evicted = Some((team_id.to_owned(), user_ids.to_vec()));
        Ok(())
    }

    async fn guard_mcp_grant(
        &self,
        requested_mcp_servers: Option<&[String]>,
        existing_object_permission_id: Option<&str>,
        is_proxy_admin: bool,
    ) -> Result<(), TeamUpdateError> {
        self.record("guard_mcp_grant");
        if let Some(error) = self.failure("guard_mcp_grant") {
            return Err(error);
        }
        if self.flags.contains(&FakeFlag::DenyMcp) {
            return Err(TeamUpdateError::http(
                403,
                "Only proxy admins can grant all-proxy MCP server access on a team.",
            ));
        }
        let mut records = self.records.lock().unwrap_or_else(PoisonError::into_inner);
        records.guarded_servers = Recorded::Captured(requested_mcp_servers.map(<[String]>::to_vec));
        records.guarded_existing_id =
            Recorded::Captured(existing_object_permission_id.map(str::to_owned));
        records.guarded_is_admin = Some(is_proxy_admin);
        drop(records);
        Ok(())
    }

    async fn update_object_permission(
        &self,
        updated_kv: &mut BTreeMap<String, JsonData>,
        _existing_object_permission_id: Option<&str>,
    ) -> Result<(), TeamUpdateError> {
        self.record("update_object_permission");
        if let Some(error) = self.failure("update_object_permission") {
            return Err(error);
        }
        match updated_kv.remove("object_permission") {
            Some(JsonData::Object(_)) => {
                updated_kv.insert(
                    "object_permission_id".to_owned(),
                    JsonData::String("perm-new".to_owned()),
                );
            }
            Some(
                JsonData::Null
                | JsonData::Bool(_)
                | JsonData::Number(_)
                | JsonData::String(_)
                | JsonData::Array(_),
            )
            | None => {}
        }
        Ok(())
    }

    fn encrypt_callback_vars(&self, metadata: &mut JsonData) -> Result<(), TeamUpdateError> {
        self.record("encrypt_callback_vars");
        if self.flags.contains(&FakeFlag::CipherFails) {
            return Err(TeamUpdateError::plain("the cipher refused the value"));
        }
        if self.flags.contains(&FakeFlag::Seal) {
            seal(metadata);
        }
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .encrypted
            .push(metadata.clone());
        Ok(())
    }

    async fn update_model_aliases(
        &self,
        aliases: Option<&BTreeMap<String, JsonData>>,
        model_id: Option<i64>,
    ) -> Result<Option<i64>, TeamUpdateError> {
        self.record("update_model_aliases");
        if let Some(error) = self.failure("update_model_aliases") {
            return Err(error);
        }
        let mut records = self.records.lock().unwrap_or_else(PoisonError::into_inner);
        records.aliases = Recorded::Captured(aliases.cloned());
        records.aliases_model_id = Recorded::Captured(model_id);
        drop(records);
        Ok(self.model_id)
    }

    async fn write_team(
        &self,
        _team_id: &str,
        data: &BTreeMap<String, JsonData>,
        guard: Option<MaxBudgetGuard>,
        now: DateTime<Utc>,
    ) -> Result<Option<LiteLLMTeamTable>, TeamUpdateError> {
        self.record("write_team");
        if let Some(error) = self.failure("write_team") {
            return Err(error);
        }
        let mut records = self.records.lock().unwrap_or_else(PoisonError::into_inner);
        records.written = Some(data.clone());
        records.guard = Recorded::Captured(guard);
        records.written_now = Some(now);
        drop(records);
        if self.flags.contains(&FakeFlag::EmptyRow) {
            return Ok(None);
        }
        Ok(self.row.clone().or_else(|| self.team.clone()))
    }

    async fn sync_access_groups(&self, _team_id: &str) -> Result<(), TeamUpdateError> {
        self.record("sync_access_groups");
        self.failure("sync_access_groups").map_or(Ok(()), Err)
    }

    async fn refresh_cache(&self, team: &LiteLLMTeamTable) -> Result<(), TeamUpdateError> {
        self.record("refresh_cache");
        if let Some(error) = self.failure("refresh_cache") {
            return Err(error);
        }
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .refreshed = Some(team.fields.base.team_id.clone());
        Ok(())
    }

    fn schedule_audit(&self, entry: &TeamUpdateAudit<'_>) {
        self.record("schedule_audit");
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .audits
            .push((
                entry.team_id.to_owned(),
                entry.before_value.to_owned(),
                entry.after_value.to_owned(),
                entry.litellm_changed_by.map(str::to_owned),
            ));
    }
}

pub(crate) struct Scenario {
    pub fake: Fake,
    pub harness: Harness,
    pub auth: UserAPIKeyAuth,
    pub principal: Principal,
}

impl Scenario {
    pub(crate) fn new() -> Self {
        let mut scenario = Self::member("admin");
        scenario.fake.role = Some(TeamRole::ProxyAdmin);
        scenario.auth = proxy_admin_auth();
        scenario.principal = principal(true);
        scenario
    }

    pub(crate) fn team_admin(editable: &[&str]) -> Self {
        let mut scenario = Self::member("alice");
        scenario.harness = Harness::new().editable(editable);
        scenario
    }

    pub(crate) fn member(user_id: &str) -> Self {
        let mut fake = Fake::new();
        fake.role = Some(TeamRole::TeamAdmin);
        Self {
            fake,
            harness: Harness::new(),
            auth: member_auth(user_id),
            principal: principal(false),
        }
    }

    pub(crate) fn run<'run>(&'run self, text: &'run str) -> Run<'run> {
        self.run_changed_by(text, None)
    }

    pub(crate) fn run_changed_by<'run>(
        &'run self,
        text: &'run str,
        litellm_changed_by: Option<&'run str>,
    ) -> Run<'run> {
        Run {
            scenario: self,
            text,
            litellm_changed_by,
        }
    }
}

pub(crate) struct Run<'run> {
    scenario: &'run Scenario,
    text: &'run str,
    litellm_changed_by: Option<&'run str>,
}

impl Run<'_> {
    pub(crate) async fn call(self) -> Result<TeamUpdateResponse, TeamUpdateError> {
        let request = UpdateTeamRequest::from_value(&json(self.text))
            .map_err(|error| TeamUpdateError::http(422, &error.to_string()))?;
        let caller = TeamUpdateCaller {
            auth: &self.scenario.auth,
            principal: &self.scenario.principal,
            litellm_changed_by: self.litellm_changed_by,
        };
        let settings = self.scenario.harness.settings();
        update_team(request, &caller, &settings, &self.scenario.fake).await
    }
}
