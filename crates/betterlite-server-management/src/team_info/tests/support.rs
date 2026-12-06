#![cfg(test)]

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::{Future, ready};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::model_budget_values::budget_config::BudgetRuntime;
use betterlite_auth::model_budget_values::spend_reads::{CachedSpend, SpendCache};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::sections::team_admin_fields::EDITABLE_FIELDS_SETTING;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMBudgetTableFull};
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::resource_rows::access_group::AccessGroupTable;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_server_base::team_access::access::{OrgRoles, TeamAccess};
use betterlite_server_base::team_access::error::TeamAccessError;
use chrono::Utc;
use jiff::tz::TimeZoneDatabase;
use serde::Deserialize;

use crate::team_fields::rows::GeneralSettingsMap;
use crate::team_info::error::TeamInfoError;
use crate::team_info::response::table::TeamInfoTeamTable;
use crate::team_info::response::{MemberBudgetSource, TeamBudgetPolicy, TeamInfoResponse};
use crate::team_info::source::{TeamInfoStore, TeamInfoStoreError, UserRow};
use crate::team_info::{NoSpendCache, TeamInfoRequest, team_info};
use crate::team_limits::durations::ZoneDurations;

pub(super) fn data(text: &str) -> JsonData {
    serde_json::from_str(text).expect("the fixture is JSON")
}

pub(super) fn auth(text: &str) -> UserAPIKeyAuth {
    let JsonData::Object(fields) = data(text) else {
        panic!("a caller fixture is an object");
    };
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the caller fixture is a key auth")
}

pub(super) fn token(text: &str) -> LiteLLMVerificationToken {
    serde_json::from_str(text).expect("the token fixture is a row")
}

pub(super) fn membership(text: &str) -> LiteLLMTeamMembership {
    serde_json::from_str(text).expect("the membership fixture is a row")
}

pub(super) fn budget(text: &str) -> LiteLLMBudgetTableFull {
    serde_json::from_str(text).expect("the budget fixture is a row")
}

pub(super) fn group(text: &str) -> AccessGroupTable {
    serde_json::from_str(text).expect("the access group fixture is a row")
}

pub(super) fn user_row(text: &str) -> UserRow {
    serde_json::from_str(text).expect("the user fixture is a row")
}

pub(super) fn decode_failure() -> TeamInfoStoreError {
    TeamInfoStoreError::from(
        serde_json::from_str::<JsonData>("{").expect_err("the text is not JSON"),
    )
}

pub(super) fn settings(fields: Option<&str>) -> GeneralSettingsMap {
    let mut entries = BTreeMap::new();
    if let Some(text) = fields {
        let value: JsonValue = serde_json::from_str(text).expect("the setting fixture is JSON");
        entries.insert(EDITABLE_FIELDS_SETTING.to_owned(), value);
    }
    GeneralSettingsMap { entries }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum StoreCall {
    Team(String),
    Keys(String, Option<i64>),
    Memberships(String),
    Budget(String),
    Users(Vec<String>),
    AccessGroups(Vec<String>),
}

#[derive(Default)]
pub(super) struct FakeStore {
    pub(super) team: Option<JsonData>,
    pub(super) team_fails: bool,
    pub(super) keys: Vec<LiteLLMVerificationToken>,
    pub(super) memberships: Vec<LiteLLMTeamMembership>,
    pub(super) budgets: BTreeMap<String, LiteLLMBudgetTableFull>,
    pub(super) budget_fails: bool,
    pub(super) users: Vec<UserRow>,
    pub(super) groups: BTreeMap<String, AccessGroupTable>,
    calls: Mutex<Vec<StoreCall>>,
}

impl FakeStore {
    pub(super) fn new(team: Option<JsonData>) -> Self {
        Self {
            team,
            team_fails: false,
            keys: Vec::new(),
            memberships: Vec::new(),
            budgets: BTreeMap::new(),
            budget_fails: false,
            users: Vec::new(),
            groups: BTreeMap::new(),
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn calls(&self) -> Vec<StoreCall> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn record(&self, call: StoreCall) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call);
    }
}

#[async_trait]
impl TeamInfoStore for FakeStore {
    async fn team(&self, team_id: &str) -> Result<Option<JsonData>, TeamInfoStoreError> {
        self.record(StoreCall::Team(team_id.to_owned()));
        if self.team_fails {
            return Err(decode_failure());
        }
        Ok(self.team.clone())
    }

    async fn keys(
        &self,
        team_id: &str,
        limit: Option<i64>,
    ) -> Result<Vec<LiteLLMVerificationToken>, TeamInfoStoreError> {
        self.record(StoreCall::Keys(team_id.to_owned(), limit));
        Ok(self.keys.clone())
    }

    async fn memberships(
        &self,
        team_id: &str,
    ) -> Result<Vec<LiteLLMTeamMembership>, TeamInfoStoreError> {
        self.record(StoreCall::Memberships(team_id.to_owned()));
        Ok(self.memberships.clone())
    }

    async fn budget(
        &self,
        budget_id: &str,
    ) -> Result<Option<LiteLLMBudgetTableFull>, TeamInfoStoreError> {
        self.record(StoreCall::Budget(budget_id.to_owned()));
        if self.budget_fails {
            return Err(decode_failure());
        }
        Ok(self.budgets.get(budget_id).cloned())
    }

    async fn users(&self, user_ids: &[String]) -> Result<Vec<UserRow>, TeamInfoStoreError> {
        self.record(StoreCall::Users(user_ids.to_vec()));
        Ok(self
            .users
            .iter()
            .filter(|row| user_ids.contains(&row.user_id))
            .cloned()
            .collect())
    }

    async fn access_groups(
        &self,
        ids: &[String],
    ) -> Result<BTreeMap<String, AccessGroupTable>, TeamInfoStoreError> {
        self.record(StoreCall::AccessGroups(ids.to_vec()));
        Ok(self.groups.clone())
    }
}

pub(super) struct OrgRolesFake {
    admins: Vec<(String, String)>,
    lookups: Mutex<Vec<(String, String)>>,
}

impl OrgRolesFake {
    pub(super) fn new(admins: &[(&str, &str)]) -> Arc<Self> {
        Arc::new(Self {
            admins: admins
                .iter()
                .map(|(user_id, organization_id)| {
                    ((*user_id).to_owned(), (*organization_id).to_owned())
                })
                .collect(),
            lookups: Mutex::new(Vec::new()),
        })
    }

    pub(super) fn lookups(&self) -> Vec<(String, String)> {
        self.lookups
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl OrgRoles for OrgRolesFake {
    async fn is_org_admin(
        &self,
        user_id: &str,
        organization_id: &str,
    ) -> Result<bool, TeamAccessError> {
        self.lookups
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((user_id.to_owned(), organization_id.to_owned()));
        Ok(self
            .admins
            .contains(&(user_id.to_owned(), organization_id.to_owned())))
    }
}

pub(super) fn access(roles: &Arc<OrgRolesFake>) -> TeamAccess {
    let concrete = Arc::clone(roles);
    let org_roles: Arc<dyn OrgRoles> = concrete;
    TeamAccess { org_roles }
}

pub(super) struct FixturePolicy;

impl TeamBudgetPolicy for FixturePolicy {
    fn default_budget_id<'metadata>(
        &self,
        metadata: Option<&'metadata BTreeMap<String, JsonData>>,
    ) -> Option<&'metadata str> {
        match metadata?.get("team_member_budget_id")? {
            JsonData::String(budget_id) => Some(budget_id.as_str()),
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::Array(_)
            | JsonData::Object(_) => None,
        }
    }

    fn member_budget_source(
        &self,
        budget_id: Option<&str>,
        default_budget_id: Option<&str>,
    ) -> MemberBudgetSource {
        if budget_id.is_some() && budget_id != default_budget_id {
            return MemberBudgetSource::Custom;
        }
        if default_budget_id.is_some() {
            return MemberBudgetSource::TeamDefault;
        }
        MemberBudgetSource::NoBudget
    }
}

// The caller, its access port and B801's setting view, bundled so run and run_store stay under five
// parameters. Copy keeps it cheap to pass into both.
#[derive(Clone, Copy)]
pub(super) struct Call<'call> {
    pub(super) auth: &'call UserAPIKeyAuth,
    pub(super) access: &'call TeamAccess,
    pub(super) settings: &'call GeneralSettingsMap,
}

pub(super) async fn run(
    store: Option<&FakeStore>,
    team_id: Option<&str>,
    key_limit: Option<i64>,
    call: Call<'_>,
) -> Result<TeamInfoResponse, TeamInfoError<Infallible>> {
    run_store(store, team_id, key_limit, call, None::<&NoSpendCache>).await
}

pub(super) async fn run_store<Store, Cache>(
    store: Option<&Store>,
    team_id: Option<&str>,
    key_limit: Option<i64>,
    call: Call<'_>,
    cache: Option<&Cache>,
) -> Result<TeamInfoResponse, TeamInfoError<Cache::Error>>
where
    Store: TeamInfoStore + ?Sized,
    Cache: SpendCache + Sync,
{
    let zones = TimeZoneDatabase::from_env();
    let durations = ZoneDurations { database: &zones };
    let runtime = BudgetRuntime {
        durations: &durations,
        now: Utc::now(),
    };
    let policy = FixturePolicy;
    let request = TeamInfoRequest {
        team_id,
        key_limit,
        caller: call.auth,
        access: call.access,
        general_settings: call.settings,
        budget_policy: &policy,
        runtime,
    };
    team_info(request, store, cache).await
}

// The limits the handler asked B8397 for, in call order.
pub(super) fn key_read_limits(store: &FakeStore, team_id: &str) -> Vec<Option<i64>> {
    store
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            StoreCall::Keys(read_team, limit) => {
                assert_eq!(
                    read_team, team_id,
                    "the key read targets the requested team"
                );
                Some(limit)
            }
            StoreCall::Team(_)
            | StoreCall::Memberships(_)
            | StoreCall::Budget(_)
            | StoreCall::Users(_)
            | StoreCall::AccessGroups(_) => None,
        })
        .collect()
}

// The wire shape of a key row: the columns key_collection_projection compares after serializing.
#[derive(Deserialize)]
pub(super) struct SerializedKey {
    pub(super) token: Option<String>,
    pub(super) user_id: Option<String>,
    pub(super) team_id: Option<String>,
    pub(super) budget_id: Option<String>,
}

pub(super) fn serialized_keys(keys: &[LiteLLMVerificationToken]) -> Vec<SerializedKey> {
    keys.iter()
        .map(|key| {
            let text = serde_json::to_string(key).expect("the key row serializes");
            serde_json::from_str(&text).expect("the serialized key row is JSON")
        })
        .collect()
}

pub(super) fn member_triples(
    info: &TeamInfoTeamTable,
) -> Vec<(Option<&str>, Option<&str>, Option<&str>)> {
    info.base
        .members_with_roles
        .iter()
        .map(|member| {
            (
                member.user_id.as_deref(),
                member.user_email.as_deref(),
                member.user_alias.as_deref(),
            )
        })
        .collect()
}

// The user ids each hydration query bound, in call order.
pub(super) fn user_calls(store: &FakeStore) -> Vec<Vec<String>> {
    store
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            StoreCall::Users(ids) => Some(ids),
            StoreCall::Team(_)
            | StoreCall::Keys(_, _)
            | StoreCall::Memberships(_)
            | StoreCall::Budget(_)
            | StoreCall::AccessGroups(_) => None,
        })
        .collect()
}

pub(super) fn access_group_detail_ids(info: &TeamInfoTeamTable) -> Vec<&str> {
    info.extra
        .access_group_details
        .as_ref()
        .expect("the details are resolved")
        .iter()
        .map(|detail| detail.access_group_id.as_str())
        .collect()
}

pub(super) fn groups_fixture() -> BTreeMap<String, AccessGroupTable> {
    BTreeMap::from([
        (
            String::from("g1"),
            group(
                r#"{"access_group_id":"g1","access_group_name":"one","access_model_names":["m1","m2"],"access_mcp_server_ids":["s1"],"access_agent_ids":["a1","a2"]}"#,
            ),
        ),
        (
            String::from("g2"),
            group(
                r#"{"access_group_id":"g2","access_group_name":"two","access_model_names":["m2","m3"],"access_mcp_server_ids":["s2"],"access_agent_ids":["a1"]}"#,
            ),
        ),
    ])
}

// One default-budget case: the seeded metadata and budget row, then what the response must show.
pub(super) struct BudgetScenario {
    pub(super) metadata: &'static str,
    pub(super) fixture_budget: Option<&'static str>,
    pub(super) budget_fails: bool,
    pub(super) expected_table: Option<&'static str>,
    pub(super) expected_lookups: &'static [&'static str],
    pub(super) expected_source: MemberBudgetSource,
}

pub(super) fn budget_store(scenario: &BudgetScenario) -> FakeStore {
    let mut budgets = BTreeMap::new();
    if let Some(budget_id) = scenario.fixture_budget {
        budgets.insert(
            budget_id.to_owned(),
            budget(&format!(
                r#"{{"budget_id":"{budget_id}","created_at":"2024-01-01T00:00:00Z"}}"#
            )),
        );
    }
    let mut store = FakeStore::new(Some(data(&format!(
        r#"{{"team_id":"t1","metadata":{}}}"#,
        scenario.metadata
    ))));
    store.budgets = budgets;
    store.budget_fails = scenario.budget_fails;
    store.memberships = vec![membership(r#"{"user_id":"u1","team_id":"t1"}"#)];
    store
}

pub(super) fn budget_table_id(response: &TeamInfoResponse) -> Option<&str> {
    response
        .team_info
        .extra
        .team_member_budget_table
        .as_ref()
        .and_then(|table| table.budget.budget_id.as_deref())
}

// The budget ids the one default-budget lookup asked for, in call order.
pub(super) fn budget_lookups(store: &FakeStore) -> Vec<String> {
    store
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            StoreCall::Budget(budget_id) => Some(budget_id),
            StoreCall::Team(_)
            | StoreCall::Keys(_, _)
            | StoreCall::Memberships(_)
            | StoreCall::Users(_)
            | StoreCall::AccessGroups(_) => None,
        })
        .collect()
}

pub(super) fn budget_memberships() -> Vec<LiteLLMTeamMembership> {
    vec![
        membership(r#"{"user_id":"u1","team_id":"t1"}"#),
        membership(r#"{"user_id":"u2","team_id":"t1","budget_id":"b1"}"#),
        membership(r#"{"user_id":"u3","team_id":"t1","budget_id":"custom"}"#),
    ]
}

pub(super) struct FixedSpends {
    pub(super) spends: BTreeMap<String, CachedSpend>,
}

impl SpendCache for FixedSpends {
    type Error = Infallible;

    fn redis_batch_get(
        &self,
        keys: &[String],
    ) -> impl Future<Output = Result<Option<BTreeMap<String, CachedSpend>>, Infallible>> + Send
    {
        let held = keys
            .iter()
            .filter_map(|key| {
                self.spends
                    .get(key)
                    .map(|spend| (key.clone(), spend.clone()))
            })
            .collect();
        ready(Ok(Some(held)))
    }

    fn memory_batch_get(
        &self,
        _keys: &[String],
    ) -> impl Future<Output = Option<Vec<Option<CachedSpend>>>> + Send {
        ready(None)
    }
}
