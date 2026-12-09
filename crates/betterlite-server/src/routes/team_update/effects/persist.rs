use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_server_base::audit_events::callbacks::{AuditCallbackFuture, AuditTaskSpawner};
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use betterlite_server_base::audit_events::sink::{AuditEventSink, ObjectAuditLog};
use betterlite_server_management::access_group_sync::team::sync_team_access_groups;
use betterlite_server_management::proxy_request_contracts::budget::BudgetNewRequest;
use betterlite_server_management::team_limits::guard::MaxBudgetGuard;
use betterlite_server_management::team_limits::write::write_team_update;
use betterlite_server_management::team_member_budgets::error::{
    BudgetWriteError, TeamMemberBudgetError,
};
use betterlite_server_management::team_member_budgets::input::{
    ClearTeamMemberBudget, MemberBudgetLimits, UpsertTeamMemberBudget,
};
use betterlite_server_management::team_member_budgets::ports::{
    MemberBudgetWrites, TeamBudgetDefaults, UuidHex,
};
use betterlite_server_management::team_member_budgets::upsert::{
    // ast-grep-ignore: no-long-names
    clear_team_member_budget_fields,
    // ast-grep-ignore: no-long-names
    upsert_team_member_budget_table,
};
use betterlite_server_management::team_org_move::model_table::{
    PostgresModelAliasRows, update_model_table,
};
use betterlite_server_management::team_update::effects::{MemberBudgetWrite, TeamUpdateAudit};
use betterlite_server_management::team_update::error::TeamUpdateError;
use betterlite_server_management::team_update::steps::columns::team_write_values;
use betterlite_server_spend::budget_api::caller::Caller as BudgetCaller;
use betterlite_server_spend::budget_api::service::BudgetContext;
use betterlite_server_spend::budget_api::store::BudgetStore;
use betterlite_server_spend::budget_api::values::{BudgetResetClock, ValuesMode};
use betterlite_server_spend::team_budget_source::team_default_budget_id;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;

// B829 writes the member budget row through its own service; the route supplies the caller and the clock.
pub(super) struct BudgetWrites<'state> {
    pub(super) store: Option<&'state dyn BudgetStore>,
    pub(super) caller: &'state BudgetCaller,
    pub(super) reset: &'state BudgetResetSettings,
    pub(super) zones: &'state TimeZoneDatabase,
}

#[cfg_attr(test, mutants::skip)]
impl BudgetWrites<'_> {
    async fn write(
        &self,
        mode: ValuesMode,
        request: BudgetNewRequest,
    ) -> Result<String, TeamMemberBudgetError> {
        let context = BudgetContext {
            store: self.store,
            caller: self.caller,
        };
        let clock = BudgetResetClock {
            now: Utc::now(),
            settings: self.reset,
            database: self.zones,
        };
        let row = context
            .write(mode, request, &clock)
            .await
            .map_err(|error| {
                TeamMemberBudgetError::Budget(BudgetWriteError::Rejected {
                    detail: error.to_string(),
                })
            })?;
        row.budget_id.ok_or_else(|| {
            TeamMemberBudgetError::Budget(BudgetWriteError::Rejected {
                detail: "the budget write returned no budget_id".to_owned(),
            })
        })
    }
}

#[async_trait]
#[cfg_attr(test, mutants::skip)]
impl MemberBudgetWrites for BudgetWrites<'_> {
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

struct RouteDefaults;

#[cfg_attr(test, mutants::skip)]
impl TeamBudgetDefaults for RouteDefaults {
    fn default_budget_id(&self, metadata: Option<&BTreeMap<String, JsonData>>) -> Option<String> {
        team_default_budget_id(metadata).map(str::to_owned)
    }
}

#[cfg_attr(test, mutants::skip)]
pub(super) async fn upsert_member_budget(
    write: MemberBudgetWrite<'_>,
    limits: &MemberBudgetLimits,
    writes: &BudgetWrites<'_>,
) -> Result<(), TeamUpdateError> {
    let defaults = RouteDefaults;
    let ids = UuidHex;
    let request = UpsertTeamMemberBudget {
        team_alias: write.existing.fields.base.team_alias.as_deref(),
        team_budget_duration: write.existing.fields.base.budget_duration.as_deref(),
        metadata: write.existing.fields.base.metadata.as_ref(),
        limits: limits.clone(),
        supplied: write.supplied,
    };
    // ast-grep-ignore: no-long-names
    upsert_team_member_budget_table(writes, &defaults, &ids, write.updated_kv, request)
        .await
        .map_err(TeamUpdateError::from)
}

#[cfg_attr(test, mutants::skip)]
pub(super) async fn clear_member_budget(
    write: MemberBudgetWrite<'_>,
    writes: &BudgetWrites<'_>,
) -> Result<(), TeamUpdateError> {
    let defaults = RouteDefaults;
    let request = ClearTeamMemberBudget {
        metadata: write.existing.fields.base.metadata.as_ref(),
        supplied: write.supplied,
    };
    // ast-grep-ignore: no-long-names
    clear_team_member_budget_fields(writes, &defaults, write.updated_kv, request)
        .await
        .map_err(TeamUpdateError::from)
}

#[cfg_attr(test, mutants::skip)]
pub(super) async fn update_model_aliases(
    aliases: Option<&BTreeMap<String, JsonData>>,
    model_id: Option<i64>,
    user_id: Option<&str>,
    store: Option<&Arc<PostgresStore>>,
) -> Result<Option<i64>, TeamUpdateError> {
    let Some(database) = store else {
        return Ok(model_id);
    };
    let rows = PostgresModelAliasRows {
        store: database.as_ref(),
    };
    update_model_table(aliases, model_id, user_id, LITELLM_PROXY_ADMIN_NAME, &rows)
        .await
        .map_err(TeamUpdateError::from)
}

// prisma.team.update(where={"team_id": team_id}, data=updated_kv), with the expected max_budget condition when one was guarded.
#[cfg_attr(test, mutants::skip)]
pub(super) async fn write_team(
    team_id: &str,
    data: &BTreeMap<String, JsonData>,
    guard: Option<MaxBudgetGuard>,
    now: DateTime<Utc>,
    store: Option<&Arc<PostgresStore>>,
) -> Result<Option<LiteLLMTeamTable>, TeamUpdateError> {
    let Some(database) = store else {
        return Err(TeamUpdateError::plain("the database is not connected"));
    };
    let columns = team_write_values(data)?;
    write_team_update(database.as_ref(), team_id, &columns, guard.as_ref(), now)
        .await
        .map_err(|error| TeamUpdateError::http(error.status_code().as_u16(), &error.to_string()))
}

#[cfg_attr(test, mutants::skip)]
pub(super) async fn sync_access_groups(
    team_id: &str,
    store: Option<&Arc<PostgresStore>>,
    invalidation: Option<&AuthInvalidation>,
) -> Result<(), TeamUpdateError> {
    let (Some(database), Some(auth_cache)) = (store, invalidation) else {
        return Err(TeamUpdateError::plain(
            "the team access group cache is not built",
        ));
    };
    sync_team_access_groups(database.as_ref(), auth_cache, team_id)
        .await
        .map_err(TeamUpdateError::from)
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn schedule_audit(
    entry: &TeamUpdateAudit<'_>,
    sink: Option<&Arc<AuditEventSink>>,
    spawner: &Arc<dyn AuditTaskSpawner>,
) {
    let Some(event_sink) = sink else {
        return;
    };
    let owned_sink = Arc::clone(event_sink);
    let object_id = entry.team_id.to_owned();
    let before_value = entry.before_value.to_owned();
    let after_value = entry.after_value.to_owned();
    let caller = entry.caller.clone();
    let header = entry.litellm_changed_by.map(str::to_owned);
    let task: AuditCallbackFuture = Box::pin(async move {
        owned_sink
            .create_object_audit_log(ObjectAuditLog {
                object_id: &object_id,
                action: AuditAction::Updated,
                litellm_changed_by: header.as_deref(),
                caller: &caller,
                litellm_proxy_admin_name: Some(LITELLM_PROXY_ADMIN_NAME),
                table_name: AuditTable::Team,
                before_value: Some(&before_value),
                after_value: Some(&after_value),
            })
            .await;
    });
    spawner.spawn(task);
}
