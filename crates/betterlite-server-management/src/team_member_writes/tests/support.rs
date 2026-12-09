use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::model_budget_values::budget_config::BudgetRuntime;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_cache::backend::BackendError;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMBudgetTableFull};
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::resource_rows::access_group::AccessGroupTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::member::{Member, MemberRole};
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_logging::end_user::EndUserCostTrackingSettings;
use betterlite_logging::private_json::error::PrivateJsonError;
use betterlite_logging::prometheus::budget_gauges::gauge::GaugeField;
use betterlite_logging::prometheus_label_projection::prometheus_label_factory::LabelSource;
use betterlite_logging::prometheus_label_schema::PrometheusLabelSettings;
use betterlite_prometheus::collector_factory::collector::{Collector, MetricUpdate, MetricValue};
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::team_access::access::{OrgRoles, TeamAccess};
use betterlite_server_base::team_access::error::TeamAccessError;
use chrono::Utc;
use jiff::tz::TimeZoneDatabase;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::member_identity::error::MemberIdentityError;
use crate::member_identity::tables::MemberIdentityTables;
use crate::member_request_contracts::members::TeamMemberAddRequest;
use crate::team_fields::rows::GeneralSettingsMap;
use crate::team_info::response::{MemberBudgetSource, TeamBudgetPolicy};
use crate::team_info::source::{TeamInfoStore, TeamInfoStoreError, UserRow};
use crate::team_limits::durations::ZoneDurations;
use crate::team_member_delete::membership::MembershipAudit;
use crate::team_member_resets::ports::ResetTeams;
use crate::team_member_writes::add::TeamMemberAdd;
use crate::team_member_writes::audit::CreatedUserAudit;
use crate::team_member_writes::error::MemberWriteError;
use crate::team_member_writes::ports::{
    MemberAddSession, MemberAdditionResult, MemberBudgetUpsert, MemberBudgetWrite,
    MemberUpdateInput, MemberUpdateOutcome, MemberUpdatePlan, MemberUpdateSession, RoleChange,
    TeamCacheEviction, UserCacheEviction,
};
use crate::team_member_writes::response::{TeamAddMemberResponse, TeamMemberUpdateResponse};
use crate::team_member_writes::update::TeamMemberUpdate;
use crate::team_membership_effects::audit::TeamMembershipAudit;
use crate::team_org_move::eviction::MembershipCacheEviction;

#[derive(Clone, Default)]
pub(crate) struct EventLog {
    entries: Arc<Mutex<Vec<String>>>,
}

impl EventLog {
    pub(crate) fn push(&self, entry: String) {
        lock(&self.entries).push(entry);
    }

    pub(crate) fn events(&self) -> Vec<String> {
        lock(&self.entries).clone()
    }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn assert_step_order(log: &[String], steps: &[&str]) {
    let positions: Vec<usize> = steps
        .iter()
        .map(|step| {
            log.iter()
                .position(|event| event.starts_with(step))
                .unwrap_or_else(|| panic!("no {step} event in {log:?}"))
        })
        .collect();
    assert!(
        positions
            .iter()
            .zip(positions.iter().skip(1))
            .all(|(before, after)| before < after),
        "{log:?}"
    );
}

#[derive(Serialize)]
struct MemberJson<'row> {
    user_id: Option<&'row str>,
    user_email: Option<&'row str>,
    role: &'row str,
}

fn from_json<T, Source>(source: Source) -> T
where
    T: DeserializeOwned,
    Source: Serialize,
{
    let value = serde_json::to_value(source).unwrap();
    serde_json::from_value(value).unwrap()
}

pub(crate) fn member(user_id: Option<&str>, user_email: Option<&str>, role: &str) -> Member {
    from_json(MemberJson {
        user_id,
        user_email,
        role,
    })
}

pub(crate) fn admin(user_id: &str) -> Member {
    member(Some(user_id), None, "admin")
}

pub(crate) fn plain_user(user_id: &str) -> Member {
    member(Some(user_id), None, "user")
}

#[derive(Serialize)]
struct TeamJson<'row> {
    team_id: &'row str,
    #[serde(skip_serializing_if = "Option::is_none")]
    team_alias: Option<&'row str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    organization_id: Option<&'row str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    metadata: Option<&'row BTreeMap<String, JsonData>>,
    members_with_roles: &'row [Member],
}

fn team_row<'row>(
    team_id: &'row str,
    alias: Option<&'row str>,
    organization_id: Option<&'row str>,
    metadata: Option<&'row BTreeMap<String, JsonData>>,
    members: &'row [Member],
) -> LiteLLMTeamTable {
    from_json(TeamJson {
        team_id,
        team_alias: alias,
        organization_id,
        metadata,
        members_with_roles: members,
    })
}

pub(crate) fn team(team_id: &str, members: &[Member]) -> LiteLLMTeamTable {
    team_row(team_id, None, None, None, members)
}

pub(crate) fn team_with_alias(team_id: &str, alias: &str, members: &[Member]) -> LiteLLMTeamTable {
    team_row(team_id, Some(alias), None, None, members)
}

pub(crate) fn team_with_organization(
    team_id: &str,
    organization_id: &str,
    members: &[Member],
) -> LiteLLMTeamTable {
    team_row(team_id, None, Some(organization_id), None, members)
}

pub(crate) fn team_with_metadata(
    team_id: &str,
    metadata: &BTreeMap<String, JsonData>,
    members: &[Member],
) -> LiteLLMTeamTable {
    team_row(team_id, None, None, Some(metadata), members)
}

pub(crate) fn metadata(entries: &[(&str, &str)]) -> BTreeMap<String, JsonData> {
    entries
        .iter()
        .map(|(name, value)| ((*name).to_owned(), JsonData::String((*value).to_owned())))
        .collect()
}

#[derive(Serialize)]
struct UserJson<'row> {
    user_id: &'row str,
    user_email: Option<&'row str>,
    teams: &'row [&'row str],
}

pub(crate) fn user(user_id: &str, email: Option<&str>, teams: &[&str]) -> LiteLLMUserTable {
    from_json(UserJson {
        user_id,
        user_email: email,
        teams,
    })
}

#[derive(Serialize)]
struct MembershipJson<'row> {
    user_id: &'row str,
    team_id: &'row str,
    budget_id: Option<&'row str>,
}

pub(crate) fn membership(
    user_id: &str,
    team_id: &str,
    budget_id: Option<&str>,
) -> LiteLLMTeamMembership {
    from_json(MembershipJson {
        user_id,
        team_id,
        budget_id,
    })
}

pub(crate) fn cached_team(team: LiteLLMTeamTable) -> LiteLLMTeamTableCachedObj {
    LiteLLMTeamTableCachedObj {
        team,
        last_refreshed_at: None,
    }
}

pub(crate) fn proxy_admin() -> UserAPIKeyAuth {
    auth(&[
        ("user_id", "admin"),
        ("user_role", "proxy_admin"),
        ("token", "sk-admin"),
    ])
}

pub(crate) fn team_admin(user_id: &str, team_id: &str) -> UserAPIKeyAuth {
    auth(&[
        ("user_id", user_id),
        ("team_id", team_id),
        ("token", "sk-team-admin"),
    ])
}

pub(crate) fn member_auth(user_id: &str) -> UserAPIKeyAuth {
    auth(&[("user_id", user_id), ("token", "sk-user")])
}

fn auth(fields: &[(&str, &str)]) -> UserAPIKeyAuth {
    let input: BTreeMap<String, JsonData> = fields
        .iter()
        .map(|(name, value)| ((*name).to_owned(), JsonData::String((*value).to_owned())))
        .collect();
    UserAPIKeyAuth::construct(AuthInput::Dict(input)).unwrap()
}

pub(crate) struct OrgAdmins {
    admins: Mutex<BTreeSet<(String, String)>>,
}

#[async_trait]
impl OrgRoles for OrgAdmins {
    async fn is_org_admin(
        &self,
        user_id: &str,
        organization_id: &str,
    ) -> Result<bool, TeamAccessError> {
        Ok(lock(&self.admins).contains(&(user_id.to_owned(), organization_id.to_owned())))
    }
}

impl OrgAdmins {
    pub(crate) fn grant(&self, user_id: &str, organization_id: &str) {
        lock(&self.admins).insert((user_id.to_owned(), organization_id.to_owned()));
    }
}

// The access port and the handle that grants org admins share one admin set.
pub(crate) fn org_access() -> (Arc<OrgAdmins>, TeamAccess) {
    let admins = Arc::new(OrgAdmins {
        admins: Mutex::new(BTreeSet::new()),
    });
    let access = TeamAccess {
        org_roles: Arc::<OrgAdmins>::clone(&admins),
    };
    (admins, access)
}

#[derive(Clone, Default)]
pub(crate) struct LogGauge {
    pub(crate) log: EventLog,
    pub(crate) labels: Vec<(String, String)>,
}

impl Collector for LogGauge {
    fn labels(&self, labels: &[(&str, &str)]) -> Self {
        Self {
            log: self.log.clone(),
            labels: labels
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
        }
    }

    fn update(&self, update: MetricUpdate) {
        let MetricUpdate::Set(MetricValue::Finite(value)) = update else {
            return;
        };
        let rendered = self
            .labels
            .iter()
            .map(|(name, label_value)| format!("{name}={label_value}"))
            .collect::<Vec<String>>()
            .join(",");
        self.log.push(format!("metric:{rendered}:{value}"));
    }
}

#[derive(Clone, Default)]
pub(crate) struct SilentGauge;

impl Collector for SilentGauge {
    fn labels(&self, _labels: &[(&str, &str)]) -> Self {
        Self
    }

    fn update(&self, _update: MetricUpdate) {}
}

pub(crate) fn gauge_field<Gauge>(collector: Gauge) -> GaugeField<Gauge>
where
    Gauge: Collector,
{
    GaugeField {
        metric_name: "litellm_team_members_metric",
        supported_labels: vec!["team".to_owned(), "team_alias".to_owned()],
        collector,
    }
}

pub(crate) struct FakeResetTeams {
    pub(crate) log: EventLog,
    team: Mutex<Option<LiteLLMTeamTableCachedObj>>,
}

impl FakeResetTeams {
    pub(crate) fn set_team(&self, team: LiteLLMTeamTable) {
        *lock(&self.team) = Some(cached_team(team));
    }

    pub(crate) fn fail(&self) {
        *lock(&self.team) = None;
    }
}

#[async_trait]
impl ResetTeams for FakeResetTeams {
    async fn team(&self, team_id: &str) -> Result<LiteLLMTeamTableCachedObj, TeamLookupError> {
        self.log.push(format!("lookup:{team_id}"));
        match lock(&self.team).clone() {
            Some(team) => Ok(team),
            None => Err(TeamLookupError::TeamNotFound {
                team_id: team_id.to_owned(),
            }),
        }
    }
}

pub(crate) struct FakeIdentity {
    pub(crate) log: EventLog,
    users: Mutex<Vec<LiteLLMUserTable>>,
}

impl FakeIdentity {
    pub(crate) fn add_user(&self, user: LiteLLMUserTable) {
        lock(&self.users).push(user);
    }

    fn matching(&self, predicate: &dyn Fn(&LiteLLMUserTable) -> bool) -> Vec<LiteLLMUserTable> {
        lock(&self.users)
            .clone()
            .into_iter()
            .filter(|user| predicate(user))
            .collect()
    }
}

type OneUser = Result<Option<LiteLLMUserTable>, MemberIdentityError>;
type ManyUsers = Result<Vec<LiteLLMUserTable>, MemberIdentityError>;

#[async_trait]
impl MemberIdentityTables for FakeIdentity {
    async fn user_by_id(&self, user_id: &str) -> OneUser {
        self.log.push(format!("identity-by-id:{user_id}"));
        Ok(self
            .matching(&|user| user.user_id == user_id)
            .into_iter()
            .next())
    }

    async fn users_by_ids(&self, user_ids: &[String]) -> ManyUsers {
        self.log
            .push(format!("identity-by-ids:{}", user_ids.join(",")));
        Ok(self.matching(&|user| user_ids.contains(&user.user_id)))
    }

    async fn users_by_email(&self, email: &str) -> ManyUsers {
        self.log.push(format!("identity-by-email:{email}"));
        Ok(self.matching(&|user| user.user_email.as_deref() == Some(email)))
    }

    async fn user_by_email_insensitive(&self, email: &str) -> OneUser {
        self.log.push(format!("identity-insensitive:{email}"));
        let found = self.matching(&|user| {
            user.user_email
                .as_deref()
                .is_some_and(|stored| stored.eq_ignore_ascii_case(email))
        });
        Ok(found.into_iter().next())
    }
}

#[derive(Clone)]
pub(crate) enum SessionFailure {
    Detail(u16, String),
    Internal(String),
}

pub(crate) struct FakeAddSession {
    pub(crate) log: EventLog,
    pub(crate) roster: Mutex<Vec<Member>>,
    pub(crate) updated_users: Mutex<Vec<LiteLLMUserTable>>,
    pub(crate) memberships: Mutex<Vec<LiteLLMTeamMembership>>,
    pub(crate) request: Mutex<Option<TeamMemberAddRequest>>,
    pub(crate) failure: Mutex<Option<SessionFailure>>,
}

impl FakeAddSession {
    pub(crate) fn set_result(
        &self,
        roster: Vec<Member>,
        users: Vec<LiteLLMUserTable>,
        memberships: Vec<LiteLLMTeamMembership>,
    ) {
        *lock(&self.roster) = roster;
        *lock(&self.updated_users) = users;
        *lock(&self.memberships) = memberships;
    }

    pub(crate) fn fail(&self, failure: SessionFailure) {
        *lock(&self.failure) = Some(failure);
    }

    pub(crate) fn recorded_request(&self) -> Option<TeamMemberAddRequest> {
        lock(&self.request).clone()
    }
}

#[async_trait]
impl MemberAddSession for FakeAddSession {
    async fn add(
        &self,
        request: &TeamMemberAddRequest,
        team: &mut LiteLLMTeamTable,
        _auth: &UserAPIKeyAuth,
    ) -> Result<MemberAdditionResult, MemberWriteError> {
        self.log.push(format!("add:{}", request.team_id));
        *lock(&self.request) = Some(request.clone());
        if let Some(failure) = lock(&self.failure).clone() {
            return Err(match failure {
                SessionFailure::Detail(status, message) => {
                    MemberWriteError::Detail { status, message }
                }
                SessionFailure::Internal(message) => MemberWriteError::Internal { message },
            });
        }
        team.fields.base.members_with_roles = lock(&self.roster).clone();
        Ok(MemberAdditionResult {
            team: team.clone(),
            updated_users: lock(&self.updated_users).clone(),
            updated_team_memberships: lock(&self.memberships).clone(),
        })
    }
}

pub(crate) struct FakeTeamCache {
    pub(crate) log: EventLog,
}

#[async_trait]
impl TeamCacheEviction for FakeTeamCache {
    async fn delete_team_object(&self, team_id: &str, team_alias: Option<&str>) {
        self.log.push(format!(
            "team-cache:{team_id}:{}",
            team_alias.unwrap_or_default()
        ));
    }
}

pub(crate) struct FakeUserCache {
    pub(crate) log: EventLog,
}

#[async_trait]
impl UserCacheEviction for FakeUserCache {
    async fn evict_users(&self, user_ids: &[String]) {
        self.log.push(format!("user-cache:{}", user_ids.join(",")));
    }
}

pub(crate) struct FakeMembershipEviction {
    pub(crate) log: EventLog,
    pub(crate) fail: AtomicBool,
}

#[async_trait]
impl MembershipCacheEviction for FakeMembershipEviction {
    async fn evict_membership(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<(), InvalidationError> {
        self.log
            .push(format!("membership-evict:{user_id}:{team_id}"));
        if self.fail.load(Relaxed) {
            return Err(InvalidationError::Memory(Box::new(
                BackendError::Unsupported("test"),
            )));
        }
        Ok(())
    }
}

pub(crate) struct FakeCreatedAudit {
    pub(crate) log: EventLog,
}

impl CreatedUserAudit for FakeCreatedAudit {
    fn schedule(
        &self,
        user: &LiteLLMUserTable,
        caller: &CallerIdentity,
        admin_name: Option<&str>,
    ) -> Result<(), MemberWriteError> {
        self.log.push(format!(
            "created-audit:{}:{}:{}",
            user.user_id,
            caller.user_id.as_deref().unwrap_or_default(),
            admin_name.unwrap_or_default()
        ));
        Ok(())
    }
}

pub(crate) struct FakeMembershipAudit {
    pub(crate) log: EventLog,
}

impl MembershipAudit for FakeMembershipAudit {
    fn schedule(&self, entry: &TeamMembershipAudit<'_>) -> Result<(), PrivateJsonError> {
        self.log.push(format!(
            "membership-audit:{}:{}->{}",
            entry.team_id,
            entry.before_members.len(),
            entry.after_members.len()
        ));
        Ok(())
    }
}

pub(crate) struct AddFixture {
    pub(crate) log: EventLog,
    pub(crate) session: FakeAddSession,
    pub(crate) identity: FakeIdentity,
    pub(crate) lookup: FakeResetTeams,
    pub(crate) org_admins: Arc<OrgAdmins>,
    pub(crate) access: TeamAccess,
    pub(crate) available_teams: Option<Vec<String>>,
    pub(crate) created_audit: FakeCreatedAudit,
    pub(crate) membership_audit: FakeMembershipAudit,
    pub(crate) team_cache: FakeTeamCache,
    pub(crate) user_cache: FakeUserCache,
    pub(crate) eviction: FakeMembershipEviction,
    pub(crate) gauge: GaugeField<LogGauge>,
    pub(crate) settings: PrometheusLabelSettings,
    pub(crate) reset: BudgetResetSettings,
    pub(crate) database: TimeZoneDatabase,
}

pub(crate) fn add_fixture() -> AddFixture {
    let log = EventLog::default();
    let (org_admins, access) = org_access();
    AddFixture {
        session: fake_add_session(&log),
        identity: FakeIdentity {
            log: log.clone(),
            users: Mutex::new(Vec::new()),
        },
        lookup: FakeResetTeams {
            log: log.clone(),
            team: Mutex::new(None),
        },
        org_admins,
        access,
        available_teams: None,
        created_audit: FakeCreatedAudit { log: log.clone() },
        membership_audit: FakeMembershipAudit { log: log.clone() },
        team_cache: FakeTeamCache { log: log.clone() },
        user_cache: FakeUserCache { log: log.clone() },
        eviction: FakeMembershipEviction {
            log: log.clone(),
            fail: AtomicBool::new(false),
        },
        gauge: gauge_field(LogGauge {
            log: log.clone(),
            labels: Vec::new(),
        }),
        settings: PrometheusLabelSettings::with_defaults(),
        reset: BudgetResetSettings::default(),
        database: TimeZoneDatabase::from_env(),
        log,
    }
}

fn fake_add_session(log: &EventLog) -> FakeAddSession {
    FakeAddSession {
        log: log.clone(),
        roster: Mutex::new(Vec::new()),
        updated_users: Mutex::new(Vec::new()),
        memberships: Mutex::new(Vec::new()),
        request: Mutex::new(None),
        failure: Mutex::new(None),
    }
}

impl AddFixture {
    pub(crate) fn service<'deps>(
        &'deps self,
        session: Option<&'deps dyn MemberAddSession>,
    ) -> TeamMemberAdd<'deps, LogGauge> {
        TeamMemberAdd {
            session,
            identity: &self.identity,
            lookup: &self.lookup,
            access: &self.access,
            available_teams: self.available_teams.as_deref(),
            created_audit: &self.created_audit,
            membership_audit: &self.membership_audit,
            team_cache: &self.team_cache,
            user_cache: &self.user_cache,
            membership_eviction: &self.eviction,
            gauge: Some(&self.gauge),
            labels: LabelSource::Values {
                settings: &self.settings,
                end_user_settings: EndUserCostTrackingSettings::default(),
            },
            reset: &self.reset,
            database: &self.database,
        }
    }

    pub(crate) async fn add(
        &self,
        request: &TeamMemberAddRequest,
        auth: &UserAPIKeyAuth,
    ) -> Result<TeamAddMemberResponse, MemberWriteError> {
        self.service(Some(&self.session))
            .add_members(request, auth)
            .await
    }
}

#[derive(Clone)]
pub(crate) struct CapturedPlan {
    pub(crate) team_id: String,
    pub(crate) user_id: String,
    pub(crate) user_email: Option<String>,
    pub(crate) role: Option<MemberRole>,
    pub(crate) existing_budget_id: Option<String>,
    pub(crate) team_default_budget_id: Option<String>,
    pub(crate) actor: String,
    pub(crate) provided: Vec<String>,
}

pub(crate) struct FakeUpdateSession {
    pub(crate) log: EventLog,
    pub(crate) team: Mutex<Option<LiteLLMTeamTable>>,
    pub(crate) plan: Mutex<Option<CapturedPlan>>,
    pub(crate) outcome: Mutex<MemberUpdateOutcome>,
    pub(crate) failure: Mutex<Option<SessionFailure>>,
}

impl FakeUpdateSession {
    pub(crate) fn set_team(&self, team: LiteLLMTeamTable) {
        *lock(&self.team) = Some(team);
    }

    pub(crate) fn fail(&self, failure: SessionFailure) {
        *lock(&self.failure) = Some(failure);
    }

    pub(crate) fn set_role_change(&self, before: Vec<Member>, after: Vec<Member>) {
        *lock(&self.outcome) = MemberUpdateOutcome {
            role_change: Some(RoleChange {
                before_members: before,
                after_members: after,
            }),
        };
    }

    pub(crate) fn captured_plan(&self) -> Option<CapturedPlan> {
        lock(&self.plan).clone()
    }
}

#[async_trait]
impl MemberUpdateSession for FakeUpdateSession {
    async fn find_team(&self, team_id: &str) -> Result<Option<LiteLLMTeamTable>, MemberWriteError> {
        self.log.push(format!("find-team:{team_id}"));
        Ok(lock(&self.team).clone())
    }

    async fn update(
        &self,
        plan: &MemberUpdatePlan<'_>,
        _budget: &dyn MemberBudgetWrite,
    ) -> Result<MemberUpdateOutcome, MemberWriteError> {
        self.log
            .push(format!("update:{}:{}", plan.team_id, plan.user_id));
        *lock(&self.plan) = Some(CapturedPlan {
            team_id: plan.team_id.to_owned(),
            user_id: plan.user_id.to_owned(),
            user_email: plan.user_email.map(str::to_owned),
            role: plan.role.clone(),
            existing_budget_id: plan.existing_budget_id.map(str::to_owned),
            team_default_budget_id: plan.team_default_budget_id.map(str::to_owned),
            actor: plan.actor.to_owned(),
            provided: plan.provided.keys().cloned().collect(),
        });
        if let Some(failure) = lock(&self.failure).clone() {
            return Err(match failure {
                SessionFailure::Detail(status, message) => {
                    MemberWriteError::Detail { status, message }
                }
                SessionFailure::Internal(message) => MemberWriteError::Internal { message },
            });
        }
        Ok(lock(&self.outcome).clone())
    }
}

pub(crate) struct NoopBudget;

#[async_trait]
impl MemberBudgetWrite for NoopBudget {
    async fn upsert(
        &self,
        _session: &betterlite_db::postgres_store::session::DbSession<'_>,
        _request: &MemberBudgetUpsert<'_>,
    ) -> Result<(), MemberWriteError> {
        Ok(())
    }
}

pub(crate) struct FakeTeamInfoStore {
    pub(crate) log: EventLog,
    team: Mutex<Option<JsonData>>,
    memberships: Mutex<Vec<LiteLLMTeamMembership>>,
    pub(crate) users: Mutex<Vec<UserRow>>,
}

impl FakeTeamInfoStore {
    pub(crate) fn set_team(
        &self,
        team: &LiteLLMTeamTable,
        memberships: Vec<LiteLLMTeamMembership>,
    ) {
        let value = serde_json::to_value(team).unwrap();
        *lock(&self.team) = Some(serde_json::from_value(value).unwrap());
        *lock(&self.memberships) = memberships;
    }
}

#[async_trait]
impl TeamInfoStore for FakeTeamInfoStore {
    async fn team(&self, team_id: &str) -> Result<Option<JsonData>, TeamInfoStoreError> {
        self.log.push(format!("info-team:{team_id}"));
        Ok(lock(&self.team).clone())
    }

    async fn keys(
        &self,
        _team_id: &str,
        limit: Option<i64>,
    ) -> Result<Vec<LiteLLMVerificationToken>, TeamInfoStoreError> {
        self.log.push(format!("info-keys:{limit:?}"));
        Ok(Vec::new())
    }

    async fn memberships(
        &self,
        _team_id: &str,
    ) -> Result<Vec<LiteLLMTeamMembership>, TeamInfoStoreError> {
        self.log.push(String::from("info-memberships"));
        Ok(lock(&self.memberships).clone())
    }

    async fn budget(
        &self,
        _budget_id: &str,
    ) -> Result<Option<LiteLLMBudgetTableFull>, TeamInfoStoreError> {
        Ok(None)
    }

    async fn users(&self, _user_ids: &[String]) -> Result<Vec<UserRow>, TeamInfoStoreError> {
        Ok(lock(&self.users).clone())
    }

    async fn access_groups(
        &self,
        _ids: &[String],
    ) -> Result<BTreeMap<String, AccessGroupTable>, TeamInfoStoreError> {
        Ok(BTreeMap::new())
    }
}

pub(crate) struct FakePolicy;

impl TeamBudgetPolicy for FakePolicy {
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
        match (budget_id, default_budget_id) {
            (Some(found), Some(default)) if found == default => MemberBudgetSource::TeamDefault,
            (Some(_), _) => MemberBudgetSource::Custom,
            (None, _) => MemberBudgetSource::NoBudget,
        }
    }
}

pub(crate) struct UpdateFixture {
    pub(crate) log: EventLog,
    pub(crate) session: FakeUpdateSession,
    pub(crate) info: FakeTeamInfoStore,
    pub(crate) org_admins: Arc<OrgAdmins>,
    pub(crate) access: TeamAccess,
    pub(crate) general_settings: GeneralSettingsMap,
    pub(crate) policy: FakePolicy,
    pub(crate) budget: NoopBudget,
    pub(crate) eviction: FakeMembershipEviction,
    pub(crate) membership_audit: FakeMembershipAudit,
    pub(crate) reset: BudgetResetSettings,
    pub(crate) database: TimeZoneDatabase,
}

pub(crate) fn update_fixture() -> UpdateFixture {
    UpdateFixture::new()
}

fn update_runtime<'deps>(durations: &'deps ZoneDurations<'deps>) -> BudgetRuntime<'deps> {
    BudgetRuntime {
        durations,
        now: Utc::now(),
    }
}

fn update_service<'deps>(
    fixture: &'deps UpdateFixture,
    durations: &'deps ZoneDurations<'deps>,
    session: Option<&'deps dyn MemberUpdateSession>,
) -> TeamMemberUpdate<'deps> {
    let UpdateFixture {
        info,
        access,
        general_settings,
        policy,
        budget,
        eviction,
        membership_audit,
        reset,
        database,
        ..
    } = fixture;
    TeamMemberUpdate {
        session,
        info: Some(info),
        access,
        general_settings,
        budget_policy: policy,
        runtime: update_runtime(durations),
        reset,
        database,
        budget,
        invalidation: eviction,
        membership_audit,
    }
}

impl UpdateFixture {
    pub(crate) fn new() -> Self {
        let log = EventLog::default();
        let (org_admins, access) = org_access();
        UpdateFixture {
            session: FakeUpdateSession {
                log: log.clone(),
                team: Mutex::new(None),
                plan: Mutex::new(None),
                outcome: Mutex::new(MemberUpdateOutcome { role_change: None }),
                failure: Mutex::new(None),
            },
            info: FakeTeamInfoStore {
                log: log.clone(),
                team: Mutex::new(None),
                memberships: Mutex::new(Vec::new()),
                users: Mutex::new(Vec::new()),
            },
            org_admins,
            access,
            general_settings: GeneralSettingsMap {
                entries: BTreeMap::new(),
            },
            policy: FakePolicy,
            budget: NoopBudget,
            eviction: FakeMembershipEviction {
                log: log.clone(),
                fail: AtomicBool::new(false),
            },
            membership_audit: FakeMembershipAudit { log: log.clone() },
            reset: BudgetResetSettings::default(),
            database: TimeZoneDatabase::from_env(),
            log,
        }
    }

    pub(crate) fn service<'deps>(
        &'deps self,
        durations: &'deps ZoneDurations<'deps>,
        session: Option<&'deps dyn MemberUpdateSession>,
    ) -> TeamMemberUpdate<'deps> {
        update_service(self, durations, session)
    }

    pub(crate) fn seed_team(
        &self,
        team: LiteLLMTeamTable,
        memberships: Vec<LiteLLMTeamMembership>,
    ) {
        self.session.set_team(team.clone());
        self.info.set_team(&team, memberships);
    }

    pub(crate) async fn update(
        &self,
        input: &MemberUpdateInput<'_>,
        auth: &UserAPIKeyAuth,
    ) -> Result<TeamMemberUpdateResponse, MemberWriteError> {
        self.run_update(input, auth, Some(&self.session)).await
    }

    pub(crate) async fn update_without_session(
        &self,
        input: &MemberUpdateInput<'_>,
        auth: &UserAPIKeyAuth,
    ) -> Result<TeamMemberUpdateResponse, MemberWriteError> {
        self.run_update(input, auth, None).await
    }

    async fn run_update(
        &self,
        input: &MemberUpdateInput<'_>,
        auth: &UserAPIKeyAuth,
        session: Option<&dyn MemberUpdateSession>,
    ) -> Result<TeamMemberUpdateResponse, MemberWriteError> {
        let durations = ZoneDurations {
            database: &self.database,
        };
        self.service(&durations, session)
            .update_member(input, auth)
            .await
    }
}

pub(crate) fn provided(fields: &[(&str, JsonData)]) -> BTreeMap<String, JsonData> {
    fields
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect()
}
