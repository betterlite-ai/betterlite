use std::collections::BTreeMap;
use std::sync::Mutex;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::session::DbSession;
use betterlite_db::team_rows::membership::{Counter, LiteLLMTeamMembership};

use crate::member_row_write::error::MemberRowWriteError;
use crate::member_row_write::fixtures::rows::{row_from, text};
use crate::member_row_write::ports::MemberTableWrites;

use super::lock;

// every table action add_new_member can issue, in the order it issued them
#[derive(Clone, Debug, PartialEq)]
pub enum Call {
    UpsertUser(BTreeMap<String, JsonData>),
    CreateUser(BTreeMap<String, JsonData>),
    FindUsersByEmail(String),
    AppendTeam {
        user_id: String,
        team_id: String,
    },
    UpsertMembership {
        user_id: String,
        team_id: String,
        budget_id: Option<String>,
    },
}

// the user and membership ports over an in-memory table pair; the Postgres tests cover the SQL itself
#[derive(Default)]
pub struct FakeTables {
    users: Mutex<BTreeMap<String, LiteLLMUserTable>>,
    memberships: Mutex<Vec<LiteLLMTeamMembership>>,
    calls: Mutex<Vec<Call>>,
    missing_user: bool,
}

impl FakeTables {
    #[must_use]
    pub fn with_users(users: Vec<LiteLLMUserTable>) -> Self {
        let mut initial = BTreeMap::new();
        for user in users {
            initial.insert(user.user_id.clone(), user);
        }
        Self {
            users: Mutex::new(initial),
            ..Self::default()
        }
    }

    // Prisma's upsert may return no record, which add_new_member handles after resolving the budget
    #[must_use]
    pub const fn missing_user(mut self) -> Self {
        self.missing_user = true;
        self
    }

    #[must_use]
    pub fn calls(&self) -> Vec<Call> {
        lock(&self.calls).clone()
    }

    #[must_use]
    pub fn user(&self, user_id: &str) -> Option<LiteLLMUserTable> {
        lock(&self.users).get(user_id).cloned()
    }

    #[must_use]
    pub fn membership(&self, user_id: &str, team_id: &str) -> Option<LiteLLMTeamMembership> {
        lock(&self.memberships)
            .iter()
            .find(|row| row.user_id == user_id && row.team_id == team_id)
            .cloned()
    }

    fn apply(&self, create: &BTreeMap<String, JsonData>) -> Option<LiteLLMUserTable> {
        if self.missing_user {
            return None;
        }
        let user_id = text(create.get("user_id"))?;
        let mut users = lock(&self.users);
        if let Some(found) = users.get(&user_id) {
            return Some(found.clone());
        }
        let row = row_from(create, &user_id);
        users.insert(user_id, row.clone());
        Some(row)
    }
}

#[async_trait]
impl MemberTableWrites for FakeTables {
    fn session<'session>(&'session self) -> Option<&'session DbSession<'session>> {
        None
    }

    async fn upsert_user(
        &self,
        create: &BTreeMap<String, JsonData>,
    ) -> Result<Option<LiteLLMUserTable>, MemberRowWriteError> {
        lock(&self.calls).push(Call::UpsertUser(create.clone()));
        Ok(self.apply(create))
    }

    async fn create_user(
        &self,
        create: &BTreeMap<String, JsonData>,
    ) -> Result<Option<LiteLLMUserTable>, MemberRowWriteError> {
        lock(&self.calls).push(Call::CreateUser(create.clone()));
        Ok(self.apply(create))
    }

    async fn find_users_by_email(
        &self,
        email: &str,
    ) -> Result<Vec<LiteLLMUserTable>, MemberRowWriteError> {
        lock(&self.calls).push(Call::FindUsersByEmail(email.to_owned()));
        Ok(lock(&self.users)
            .values()
            .filter(|row| row.user_email.as_deref() == Some(email))
            .cloned()
            .collect())
    }

    async fn append_team_if_absent(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<(), MemberRowWriteError> {
        lock(&self.calls).push(Call::AppendTeam {
            user_id: user_id.to_owned(),
            team_id: team_id.to_owned(),
        });
        let mut users = lock(&self.users);
        if let Some(row) = users.get_mut(user_id)
            && !row.teams.iter().any(|team| team == team_id)
        {
            row.teams.push(team_id.to_owned());
        }
        Ok(())
    }

    async fn upsert_membership(
        &self,
        user_id: &str,
        team_id: &str,
        budget_id: Option<&str>,
    ) -> Result<LiteLLMTeamMembership, MemberRowWriteError> {
        lock(&self.calls).push(Call::UpsertMembership {
            user_id: user_id.to_owned(),
            team_id: team_id.to_owned(),
            budget_id: budget_id.map(str::to_owned),
        });
        let mut memberships = lock(&self.memberships);
        if let Some(found) = memberships
            .iter()
            .find(|row| row.user_id == user_id && row.team_id == team_id)
        {
            return Ok(found.clone());
        }
        let row = LiteLLMTeamMembership {
            user_id: user_id.to_owned(),
            team_id: team_id.to_owned(),
            budget_id: budget_id.map(str::to_owned),
            spend: Counter::default(),
            total_spend: Counter::default(),
            litellm_budget_table: None,
        };
        memberships.push(row.clone());
        Ok(row)
    }
}
