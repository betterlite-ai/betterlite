use std::collections::BTreeMap;
use std::sync::Mutex;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::session::DbSession;
use betterlite_db::team_rows::membership::{Counter, LiteLLMTeamMembership};
use betterlite_server_base::key_fields::values::Amount;

use crate::member_row_write::error::MemberRowWriteError;
use crate::member_row_write::fixtures::rows::stored_user;
use crate::member_row_write::ports::{
    MemberBudgetRequest, MemberBudgetSelection, MemberTableWrites,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WriteCall {
    UpsertUser(String),
    CreateUser(String),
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

// the write ports add_new_member issues, over recorded calls; a named email can fail like a duplicate row
#[derive(Default)]
pub(crate) struct FakeWrites {
    fail_email: Mutex<Option<String>>,
    calls: Mutex<Vec<WriteCall>>,
}

impl FakeWrites {
    pub(crate) fn failing_email(email: &str) -> Self {
        let writes = Self::default();
        *writes.fail_email.lock().unwrap() = Some(email.to_owned());
        writes
    }

    pub(crate) fn calls(&self) -> Vec<WriteCall> {
        self.calls.lock().unwrap().clone()
    }

    fn user_row(create: &BTreeMap<String, JsonData>) -> LiteLLMUserTable {
        let user_id = text_field(create, "user_id").unwrap_or_default();
        stored_user(&user_id, text_field(create, "user_email"), Vec::new())
    }
}

fn text_field<'map>(create: &'map BTreeMap<String, JsonData>, key: &str) -> Option<&'map str> {
    let Some(JsonData::String(value)) = create.get(key) else {
        return None;
    };
    Some(value)
}

#[async_trait]
impl MemberTableWrites for FakeWrites {
    fn session(&self) -> Option<&DbSession<'_>> {
        None
    }

    async fn upsert_user(
        &self,
        create: &BTreeMap<String, JsonData>,
    ) -> Result<Option<LiteLLMUserTable>, MemberRowWriteError> {
        let row = Self::user_row(create);
        self.calls
            .lock()
            .unwrap()
            .push(WriteCall::UpsertUser(row.user_id.clone()));
        Ok(Some(row))
    }

    async fn create_user(
        &self,
        create: &BTreeMap<String, JsonData>,
    ) -> Result<Option<LiteLLMUserTable>, MemberRowWriteError> {
        let row = Self::user_row(create);
        self.calls
            .lock()
            .unwrap()
            .push(WriteCall::CreateUser(row.user_id.clone()));
        Ok(Some(row))
    }

    async fn find_users_by_email(
        &self,
        email: &str,
    ) -> Result<Vec<LiteLLMUserTable>, MemberRowWriteError> {
        self.calls
            .lock()
            .unwrap()
            .push(WriteCall::FindUsersByEmail(email.to_owned()));
        if self.fail_email.lock().unwrap().as_deref() == Some(email) {
            return Err(MemberRowWriteError::MultipleUsers);
        }
        Ok(Vec::new())
    }

    async fn append_team_if_absent(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<(), MemberRowWriteError> {
        self.calls.lock().unwrap().push(WriteCall::AppendTeam {
            user_id: user_id.to_owned(),
            team_id: team_id.to_owned(),
        });
        Ok(())
    }

    async fn upsert_membership(
        &self,
        user_id: &str,
        team_id: &str,
        budget_id: Option<&str>,
    ) -> Result<LiteLLMTeamMembership, MemberRowWriteError> {
        self.calls
            .lock()
            .unwrap()
            .push(WriteCall::UpsertMembership {
                user_id: user_id.to_owned(),
                team_id: team_id.to_owned(),
                budget_id: budget_id.map(str::to_owned),
            });
        Ok(LiteLLMTeamMembership {
            user_id: user_id.to_owned(),
            team_id: team_id.to_owned(),
            budget_id: budget_id.map(str::to_owned),
            spend: Counter::default(),
            total_spend: Counter::default(),
            litellm_budget_table: None,
        })
    }
}

// the same fake writes on the caller's open transaction, so the budget resolves on that connection
pub(crate) struct SessionWrites<'transaction, 'client> {
    pub(crate) session: &'transaction DbSession<'client>,
    pub(crate) inner: FakeWrites,
}

#[async_trait]
impl MemberTableWrites for SessionWrites<'_, '_> {
    fn session(&self) -> Option<&DbSession<'_>> {
        Some(self.session)
    }

    async fn upsert_user(
        &self,
        create: &BTreeMap<String, JsonData>,
    ) -> Result<Option<LiteLLMUserTable>, MemberRowWriteError> {
        self.inner.upsert_user(create).await
    }

    async fn create_user(
        &self,
        create: &BTreeMap<String, JsonData>,
    ) -> Result<Option<LiteLLMUserTable>, MemberRowWriteError> {
        self.inner.create_user(create).await
    }

    async fn find_users_by_email(
        &self,
        email: &str,
    ) -> Result<Vec<LiteLLMUserTable>, MemberRowWriteError> {
        self.inner.find_users_by_email(email).await
    }

    async fn append_team_if_absent(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<(), MemberRowWriteError> {
        self.inner.append_team_if_absent(user_id, team_id).await
    }

    async fn upsert_membership(
        &self,
        user_id: &str,
        team_id: &str,
        budget_id: Option<&str>,
    ) -> Result<LiteLLMTeamMembership, MemberRowWriteError> {
        self.inner
            .upsert_membership(user_id, team_id, budget_id)
            .await
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BudgetRecord {
    pub(crate) max_budget_in_team: Option<Amount>,
    pub(crate) allowed_models: Option<Vec<String>>,
    pub(crate) budget_duration: Option<String>,
    pub(crate) default_team_budget_id: Option<String>,
    pub(crate) actor: String,
    pub(crate) has_session: bool,
}

pub(crate) struct RecordingBudget {
    budget_id: Option<String>,
    calls: Mutex<Vec<BudgetRecord>>,
}

impl RecordingBudget {
    pub(crate) const fn resolving(budget_id: Option<String>) -> Self {
        Self {
            budget_id,
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn calls(&self) -> Vec<BudgetRecord> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl MemberBudgetSelection for RecordingBudget {
    async fn resolve<'call>(
        &self,
        request: &'call MemberBudgetRequest<'call>,
        session: Option<&'call DbSession<'call>>,
    ) -> Result<Option<String>, MemberRowWriteError> {
        self.calls.lock().unwrap().push(BudgetRecord {
            max_budget_in_team: request.max_budget_in_team,
            allowed_models: request.allowed_models.map(<[String]>::to_vec),
            budget_duration: request.budget_duration.map(str::to_owned),
            default_team_budget_id: request.default_team_budget_id.map(str::to_owned),
            actor: request.actor.to_owned(),
            has_session: session.is_some(),
        });
        Ok(self.budget_id.clone())
    }
}
