mod tests;

use std::collections::BTreeMap;
use std::io;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_management::bulk_user_write::error::BulkWriteError;
use betterlite_server_management::bulk_user_write::ports::{
    MemberBudgetResolver, NewMemberBudget, RosterTransaction,
};
use betterlite_server_spend::budget_api::values::BudgetResetClock;
use betterlite_server_spend::member_budget_patch::error::MemberBudgetError;
use betterlite_server_spend::member_budget_patch::ports::BudgetTable;
use betterlite_server_spend::member_budget_patch::record::BudgetRecord;
use betterlite_server_spend::member_budget_patch::resolve::{
    NewMemberBudgetRequest, resolve_member_budget_id,
};

pub(super) struct Budgets<'call> {
    pub actor: &'call str,
    pub clock: BudgetResetClock<'call>,
}

struct Table<'call>(&'call dyn RosterTransaction);

#[async_trait]
impl MemberBudgetResolver for Budgets<'_> {
    async fn resolve(
        &self,
        transaction: &dyn RosterTransaction,
        request: &NewMemberBudget<'_>,
    ) -> Result<Option<String>, BulkWriteError> {
        let table = Table(transaction);
        let wanted = NewMemberBudgetRequest {
            max_budget_in_team: request.max_budget_in_team,
            allowed_models: request.allowed_models,
            budget_duration: request.budget_duration,
            default_team_budget_id: request.default_team_budget_id,
        };
        resolve_member_budget_id(&table, None, &wanted, self.actor, &self.clock)
            .await
            .map_err(|error| BulkWriteError::Payload {
                source: serde_json::Error::io(io::Error::other(error)),
            })
    }
}

#[async_trait]
impl BudgetTable for Table<'_> {
    async fn find_unique(
        &self,
        budget_id: &str,
    ) -> Result<Option<BudgetRecord>, MemberBudgetError> {
        let row = self.0.find_budget(budget_id).await.map_err(|error| {
            MemberBudgetError::Decode(serde_json::Error::io(io::Error::other(error)))
        })?;
        row.map(|budget| budget_record(budget.budget_id))
            .transpose()
    }
    async fn create(
        &self,
        data: BTreeMap<String, JsonData>,
    ) -> Result<BudgetRecord, MemberBudgetError> {
        let row = self.0.create_budget(&data).await.map_err(|error| {
            MemberBudgetError::Decode(serde_json::Error::io(io::Error::other(error)))
        })?;
        budget_record(row.budget_id)
    }
    async fn update(
        &self,
        _budget_id: &str,
        _data: BTreeMap<String, JsonData>,
    ) -> Result<(), MemberBudgetError> {
        // B862's create-member resolver never updates a budget row.
        Err(MemberBudgetError::MissingRow)
    }
}

fn budget_record(budget_id: String) -> Result<BudgetRecord, MemberBudgetError> {
    // Bulk roster writes pass no duration; B862 reads only the id of a shared default.
    let record = BTreeMap::from([("budget_id", budget_id)]);
    let text = serde_json::to_string(&record).map_err(MemberBudgetError::Encode)?;
    serde_json::from_str(&text).map_err(MemberBudgetError::Decode)
}
