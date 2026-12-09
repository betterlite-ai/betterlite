use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::member::Member;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_base::team_access::access::{OrgRoles, TeamAccess};
use betterlite_server_base::team_access::error::TeamAccessError;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::member_request_contracts::members::TeamMemberAddRequest;
use crate::team_member_bulk::ports::{
    AddedMembers, BulkMemberAdd, TeamPermissionRow, TeamPermissionTables, TeamPermissionUpdate,
    UserIdentity,
};
use crate::team_member_resets::ports::ResetTeams;
use crate::team_member_writes::error::MemberWriteError;

pub(crate) fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap()
}

pub(crate) fn auth(fields: &[(&str, &str)]) -> UserAPIKeyAuth {
    let input: BTreeMap<String, JsonData> = fields
        .iter()
        .map(|(name, value)| ((*name).to_owned(), JsonData::String((*value).to_owned())))
        .collect();
    UserAPIKeyAuth::construct(AuthInput::Dict(input)).unwrap()
}

pub(crate) fn proxy_admin() -> UserAPIKeyAuth {
    auth(&[
        ("user_id", "admin"),
        ("user_role", "proxy_admin"),
        ("token", "sk-admin"),
    ])
}

pub(crate) fn admin_viewer() -> UserAPIKeyAuth {
    auth(&[
        ("user_id", "viewer"),
        ("user_role", "proxy_admin_viewer"),
        ("token", "sk-viewer"),
    ])
}

pub(crate) fn plain_user(user_id: &str) -> UserAPIKeyAuth {
    auth(&[("user_id", user_id), ("token", "sk-user")])
}

#[derive(Serialize)]
struct MemberJson<'row> {
    user_id: Option<&'row str>,
    user_email: Option<&'row str>,
    role: &'row str,
}

pub(crate) fn member(user_id: Option<&str>, user_email: Option<&str>, role: &str) -> Member {
    from_json(MemberJson {
        user_id,
        user_email,
        role,
    })
}

pub(crate) fn plain(user_id: &str) -> Member {
    member(Some(user_id), None, "user")
}

pub(crate) fn team_admin_member(user_id: &str) -> Member {
    member(Some(user_id), None, "admin")
}

pub(crate) fn identity(user_id: &str, user_email: Option<&str>) -> UserIdentity {
    UserIdentity {
        user_id: user_id.to_owned(),
        user_email: user_email.map(str::to_owned),
    }
}

#[derive(Serialize)]
struct TeamJson<'row> {
    team_id: &'row str,
    #[serde(skip_serializing_if = "Option::is_none")]
    organization_id: Option<&'row str>,
    members_with_roles: &'row [Member],
    #[serde(skip_serializing_if = "Option::is_none")]
    team_member_permissions: Option<&'row [String]>,
}

pub(crate) fn team(
    team_id: &str,
    roster: &[Member],
    organization_id: Option<&str>,
    permissions: Option<&[String]>,
) -> LiteLLMTeamTable {
    from_json(TeamJson {
        team_id,
        organization_id,
        members_with_roles: roster,
        team_member_permissions: permissions,
    })
}

pub(crate) fn cached(team: LiteLLMTeamTable) -> LiteLLMTeamTableCachedObj {
    LiteLLMTeamTableCachedObj {
        team,
        last_refreshed_at: None,
    }
}

pub(crate) fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn from_json<T, Source>(source: Source) -> T
where
    T: DeserializeOwned,
    Source: Serialize,
{
    let value = serde_json::to_value(source).unwrap();
    serde_json::from_value(value).unwrap()
}

pub(crate) struct FakeLookup {
    pub(crate) team: Mutex<Option<LiteLLMTeamTable>>,
}

impl FakeLookup {
    pub(crate) fn new(team: LiteLLMTeamTable) -> Self {
        Self {
            team: Mutex::new(Some(team)),
        }
    }

    pub(crate) fn set(&self, team: LiteLLMTeamTable) {
        *lock(&self.team) = Some(team);
    }
}

#[async_trait]
impl ResetTeams for FakeLookup {
    async fn team(&self, team_id: &str) -> Result<LiteLLMTeamTableCachedObj, TeamLookupError> {
        let found = lock(&self.team).clone();
        found.map_or_else(
            || {
                Err(TeamLookupError::TeamNotFound {
                    team_id: team_id.to_owned(),
                })
            },
            |team| Ok(cached(team)),
        )
    }
}

#[derive(Clone)]
pub(crate) enum FakeReply {
    Added(AddedMembers),
    Failed { status: u16, message: String },
}

impl FakeReply {
    fn result(&self) -> Result<AddedMembers, MemberWriteError> {
        match self {
            Self::Added(added) => Ok(added.clone()),
            Self::Failed { status, message } => Err(MemberWriteError::Detail {
                status: *status,
                message: message.clone(),
            }),
        }
    }
}

pub(crate) struct FakeAdd {
    pub(crate) users: Mutex<Vec<UserIdentity>>,
    pub(crate) reply: FakeReply,
    pub(crate) requests: Mutex<Vec<TeamMemberAddRequest>>,
}

impl FakeAdd {
    pub(crate) fn new(reply: FakeReply) -> Self {
        Self::with_users(reply, Vec::new())
    }

    pub(crate) fn with_users(reply: FakeReply, users: Vec<UserIdentity>) -> Self {
        Self {
            users: Mutex::new(users),
            reply,
            requests: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl BulkMemberAdd for FakeAdd {
    async fn all_users(&self) -> Result<Vec<UserIdentity>, MemberWriteError> {
        Ok(lock(&self.users).clone())
    }

    async fn add(
        &self,
        request: &TeamMemberAddRequest,
        _auth: &UserAPIKeyAuth,
    ) -> Result<AddedMembers, MemberWriteError> {
        lock(&self.requests).push(request.clone());
        self.reply.result()
    }
}

pub(crate) fn added(
    users: Vec<BTreeMap<String, JsonData>>,
    memberships: Vec<BTreeMap<String, JsonData>>,
) -> AddedMembers {
    let mut updated_team = BTreeMap::new();
    updated_team.insert(
        String::from("team_id"),
        JsonData::String(String::from("t1")),
    );
    AddedMembers {
        updated_team,
        updated_users: users,
        updated_team_memberships: memberships,
    }
}

pub(crate) fn object(entries: &[(&str, &str)]) -> BTreeMap<String, JsonData> {
    entries
        .iter()
        .map(|(name, value)| ((*name).to_owned(), JsonData::String((*value).to_owned())))
        .collect()
}

pub(crate) struct FakeTables {
    pub(crate) teams: Mutex<BTreeMap<String, Option<Vec<String>>>>,
    pub(crate) pages: Mutex<VecDeque<Vec<TeamPermissionRow>>>,
    pub(crate) page_calls: Mutex<Vec<(Option<String>, usize)>>,
    pub(crate) writes: Mutex<Vec<Vec<TeamPermissionUpdate>>>,
}

impl FakeTables {
    pub(crate) fn new(teams: &[(&str, Option<&[&str]>)]) -> Self {
        let stored = teams
            .iter()
            .map(|(team_id, permissions)| ((*team_id).to_owned(), (*permissions).map(strings)))
            .collect();
        Self {
            teams: Mutex::new(stored),
            pages: Mutex::new(VecDeque::new()),
            page_calls: Mutex::new(Vec::new()),
            writes: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn queue_pages(&self, pages: Vec<Vec<TeamPermissionRow>>) {
        *lock(&self.pages) = VecDeque::from(pages);
    }

    pub(crate) fn written(&self) -> Vec<TeamPermissionUpdate> {
        lock(&self.writes).concat()
    }
}

#[async_trait]
impl TeamPermissionTables for FakeTables {
    async fn update_permissions(
        &self,
        team_id: &str,
        permissions: &[String],
    ) -> Result<Option<LiteLLMTeamTable>, MemberWriteError> {
        let mut teams = lock(&self.teams);
        if !teams.contains_key(team_id) {
            return Ok(None);
        }
        teams.insert(team_id.to_owned(), Some(permissions.to_vec()));
        drop(teams);
        Ok(Some(team(team_id, &[], None, Some(permissions))))
    }

    async fn by_ids(
        &self,
        team_ids: &[String],
    ) -> Result<Vec<TeamPermissionRow>, MemberWriteError> {
        let teams = lock(&self.teams);
        Ok(team_ids
            .iter()
            .filter_map(|team_id| {
                teams.get(team_id).map(|permissions| TeamPermissionRow {
                    team_id: team_id.clone(),
                    team_member_permissions: permissions.clone(),
                })
            })
            .collect())
    }

    async fn page_after(
        &self,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<Vec<TeamPermissionRow>, MemberWriteError> {
        lock(&self.page_calls).push((cursor.map(str::to_owned), limit));
        Ok(lock(&self.pages).pop_front().unwrap_or_default())
    }

    async fn write_permissions(
        &self,
        updates: &[TeamPermissionUpdate],
    ) -> Result<(), MemberWriteError> {
        lock(&self.writes).push(updates.to_vec());
        Ok(())
    }
}

pub(crate) struct OrgAdmins {
    pub(crate) admins: Mutex<BTreeSet<(String, String)>>,
}

impl OrgAdmins {
    pub(crate) fn with_admin(user_id: &str, organization_id: &str) -> Self {
        let mut admins = BTreeSet::new();
        admins.insert((user_id.to_owned(), organization_id.to_owned()));
        Self {
            admins: Mutex::new(admins),
        }
    }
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

pub(crate) fn access(org_admins: OrgAdmins) -> TeamAccess {
    TeamAccess {
        org_roles: Arc::new(org_admins),
    }
}

pub(crate) fn row(team_id: &str, permissions: Option<&[&str]>) -> TeamPermissionRow {
    TeamPermissionRow {
        team_id: team_id.to_owned(),
        team_member_permissions: permissions.map(strings),
    }
}
