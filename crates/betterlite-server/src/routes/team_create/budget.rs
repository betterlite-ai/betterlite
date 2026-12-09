use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::session::DbSession;
use betterlite_db::resource_repository::budget::BudgetRepository;
use betterlite_db::resource_repository::table::{KeyFilter, RowWrite};
use betterlite_redis::config_sync::table_actions::TableActions as _;
use betterlite_server_management::member_row_write::error::MemberRowWriteError;
use betterlite_server_management::member_row_write::ports::{
    MemberBudgetRequest, MemberBudgetSelection,
};
use betterlite_server_management::proxy_request_contracts::budget::BudgetNewRequest;
use betterlite_server_management::team_member_budgets::error::{
    BudgetWriteError, TeamMemberBudgetError,
};
use betterlite_server_management::team_member_budgets::ports::MemberBudgetWrites;
use betterlite_server_spend::budget_api::caller::Caller;
use betterlite_server_spend::budget_api::error::BudgetApiError;
use betterlite_server_spend::budget_api::service::BudgetContext;
use betterlite_server_spend::budget_api::store::BudgetStore;
use betterlite_server_spend::budget_api::values::{BudgetResetClock, ValuesMode};
use betterlite_server_spend::member_budget_patch::error::MemberBudgetError;
use betterlite_server_spend::member_budget_patch::ports::BudgetTable;
use betterlite_server_spend::member_budget_patch::record::BudgetRecord;
use betterlite_server_spend::member_budget_patch::resolve::{
    NewMemberBudgetRequest, resolve_member_budget_id,
};

// The create and update the team flow reaches, over the same budget table /budget/new writes through.
pub(super) struct TeamBudgetWrites<'store> {
    pub store: &'store dyn BudgetStore,
    pub actor: String,
    pub clock: BudgetResetClock<'store>,
}

impl TeamBudgetWrites<'_> {
    async fn write(
        &self,
        mode: ValuesMode,
        request: BudgetNewRequest,
    ) -> Result<String, TeamMemberBudgetError> {
        let caller = Caller {
            user_id: Some(self.actor.clone()),
            user_role: None,
            admin_view: true,
        };
        let context = BudgetContext {
            store: Some(self.store),
            caller: &caller,
        };
        let row = context
            .write(mode, request, &self.clock)
            .await
            .map_err(budget_write_error)?;
        row.budget_id.ok_or_else(missing_budget_id)
    }
}

fn missing_budget_id() -> TeamMemberBudgetError {
    TeamMemberBudgetError::Budget(BudgetWriteError::Rejected {
        detail: String::from("the budget row has no budget id"),
    })
}

// new_budget answers its two refusals as HTTPExceptions; every other failure is re-raised into new_team's 500
pub(super) fn budget_write_error(error: BudgetApiError) -> TeamMemberBudgetError {
    let detail = match &error {
        BudgetApiError::BadRequest { detail } => Some(detail.clone()),
        BudgetApiError::Duplicate { budget_id } => {
            Some(format!("Budget with id '{budget_id}' already exists."))
        }
        BudgetApiError::DbNotConnected { .. }
        | BudgetApiError::NoDbConnected
        | BudgetApiError::MissingRow
        | BudgetApiError::Caller(_)
        | BudgetApiError::Store(_)
        | BudgetApiError::Reset(_) => None,
    };
    detail.map_or_else(
        || TeamMemberBudgetError::Budget(BudgetWriteError::Failed(Box::new(error))),
        |refusal| TeamMemberBudgetError::Budget(BudgetWriteError::Rejected { detail: refusal }),
    )
}

#[async_trait]
impl MemberBudgetWrites for TeamBudgetWrites<'_> {
    async fn new_budget(&self, request: BudgetNewRequest) -> Result<String, TeamMemberBudgetError> {
        self.write(ValuesMode::Create, request).await
    }

    async fn update_budget(
        &self,
        request: BudgetNewRequest,
    ) -> Result<String, TeamMemberBudgetError> {
        self.write(ValuesMode::Update, request).await
    }
}

// B862's member budget selection over the budget repository the route already holds.
pub(super) struct TeamBudgetSelection<'store> {
    pub client: PrismaClient<'store>,
    pub clock: BudgetResetClock<'store>,
}

#[async_trait]
impl BudgetTable for TeamBudgetSelection<'_> {
    async fn find_unique(
        &self,
        budget_id: &str,
    ) -> Result<Option<BudgetRecord>, MemberBudgetError> {
        let repository = BudgetRepository::new(Some(self.client));
        let table = repository.table().map_err(MemberBudgetError::Access)?;
        let rows = table
            .actions
            .find::<BudgetRecord>(KeyFilter::Equal(budget_id))
            .await
            .map_err(MemberBudgetError::Table)?;
        Ok(rows.into_iter().next())
    }

    async fn create(
        &self,
        data: BTreeMap<String, JsonData>,
    ) -> Result<BudgetRecord, MemberBudgetError> {
        let repository = BudgetRepository::new(Some(self.client));
        let table = repository.table().map_err(MemberBudgetError::Access)?;
        let row = table
            .create(RowWrite(data))
            .await
            .map_err(MemberBudgetError::Table)?;
        let text = serde_json::to_string(&row).map_err(MemberBudgetError::Encode)?;
        serde_json::from_str(&text).map_err(MemberBudgetError::Decode)
    }

    async fn update(
        &self,
        budget_id: &str,
        data: BTreeMap<String, JsonData>,
    ) -> Result<(), MemberBudgetError> {
        let repository = BudgetRepository::new(Some(self.client));
        let table = repository.table().map_err(MemberBudgetError::Access)?;
        let updated = table
            .update(RowWrite(data), budget_id.to_owned())
            .await
            .map_err(MemberBudgetError::Table)?;
        if updated.is_none() {
            return Err(MemberBudgetError::MissingRow);
        }
        Ok(())
    }
}

#[async_trait]
impl MemberBudgetSelection for TeamBudgetSelection<'_> {
    async fn resolve<'call>(
        &self,
        request: &'call MemberBudgetRequest<'call>,
        _session: Option<&'call DbSession<'call>>,
    ) -> Result<Option<String>, MemberRowWriteError> {
        let spend_request = NewMemberBudgetRequest {
            max_budget_in_team: request.max_budget_in_team,
            allowed_models: request.allowed_models,
            budget_duration: request.budget_duration,
            default_team_budget_id: request.default_team_budget_id,
        };
        resolve_member_budget_id(self, None, &spend_request, request.actor, &self.clock)
            .await
            .map_err(|error| MemberRowWriteError::Budget(Box::new(error)))
    }
}
