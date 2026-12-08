use std::sync::Mutex;

use async_trait::async_trait;
use betterlite_db::postgres_store::session::DbSession;
use betterlite_server_base::key_fields::values::Amount;

use crate::member_row_write::error::MemberRowWriteError;
use crate::member_row_write::ports::{MemberBudgetRequest, MemberBudgetSelection};

use super::lock;

// one _resolve_member_budget_id call, as add_new_member made it
#[derive(Clone, Debug, PartialEq)]
pub struct BudgetCall {
    pub max_budget_in_team: Option<Amount>,
    pub allowed_models: Option<Vec<String>>,
    pub budget_duration: Option<String>,
    pub default_team_budget_id: Option<String>,
    pub actor: String,
    pub has_session: bool,
}

pub struct FakeBudget {
    budget_id: Option<String>,
    calls: Mutex<Vec<BudgetCall>>,
}

impl FakeBudget {
    #[must_use]
    pub const fn resolving(budget_id: Option<String>) -> Self {
        Self {
            budget_id,
            calls: Mutex::new(Vec::new()),
        }
    }

    #[must_use]
    pub fn calls(&self) -> Vec<BudgetCall> {
        lock(&self.calls).clone()
    }
}

#[async_trait]
impl MemberBudgetSelection for FakeBudget {
    async fn resolve<'call>(
        &self,
        request: &'call MemberBudgetRequest<'call>,
        session: Option<&'call DbSession<'call>>,
    ) -> Result<Option<String>, MemberRowWriteError> {
        lock(&self.calls).push(BudgetCall {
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

// the budget port after the user rows are already written
pub struct FailingBudget;

#[async_trait]
impl MemberBudgetSelection for FailingBudget {
    async fn resolve<'call>(
        &self,
        _request: &'call MemberBudgetRequest<'call>,
        _session: Option<&'call DbSession<'call>>,
    ) -> Result<Option<String>, MemberRowWriteError> {
        Err(MemberRowWriteError::Budget(Box::new(
            std::io::Error::other("injected budget failure"),
        )))
    }
}
