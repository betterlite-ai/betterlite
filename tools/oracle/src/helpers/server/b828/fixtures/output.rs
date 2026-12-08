use std::collections::BTreeMap;

use axum::body::to_bytes;
use axum::response::Response;
use betterlite_config::sections::member_row_write::Settings as MemberRowWriteSettings;
use betterlite_db::budget_permission_rows::{
    JsonData, LiteLLMBudgetTable, OrganizationMembership, Timestamp,
};
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_models::decisions::Json;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::HelperResult;
use betterlite_server_management::member_request_contracts::members::{
    OrganizationMemberAddRequest, OrganizationMemberDeleteRequest, OrganizationMemberUpdateRequest,
};
use betterlite_server_management::organization_members::fixtures::memory::MemoryMemberStore;
use betterlite_server_management::organization_members::fixtures::seed::MemberFaults;
use betterlite_server_management::organization_members::response::{
    add_response, delete_response, update_response,
};
use betterlite_server_management::organization_members::service::add::add_members;
use betterlite_server_management::organization_members::service::delete::delete_members;
use betterlite_server_management::organization_members::service::update::update_members;
use betterlite_server_management::organization_members::service::{
    AddContext, DeleteContext, MemberCaller, MemberDefaults, UpdateContext,
};
use betterlite_server_management::organization_members::store::{
    DeletedMembership, OrganizationMemberStore,
};
use rust_decimal::Decimal;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::runtime::Builder;

use super::input::{Endpoint, Input};

pub(crate) fn answer(input: &Input) -> HelperResult {
    let runtime = Builder::new_current_thread().enable_all().build()?;
    runtime.block_on(run(input))
}

async fn run(input: &Input) -> Result<Value, Box<HelperError>> {
    let store = MemoryMemberStore::seeded(&input.seed, MemberFaults::default()).or_value_error()?;
    let tables: Option<&dyn OrganizationMemberStore> =
        if input.database { Some(&store) } else { None };
    let caller = caller_of(input);
    let request: Json = serde_json::from_value(input.request.clone())?;
    let response = endpoint_response(input.endpoint, tables, &store, &caller, &request).await?;
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .or_value_error()?;
    let body = serde_json::from_slice::<Value>(&bytes)?;
    let state = if input.database {
        state_of(&store)
    } else {
        Value::Null
    };
    Ok(json!({ "status": status, "body": body, "state": state }))
}

fn caller_of(input: &Input) -> MemberCaller {
    MemberCaller {
        user_id: input.caller.user_id.clone(),
        user_role: input.caller.user_role.clone(),
        admin_view: matches!(
            input.caller.user_role.as_deref(),
            Some("proxy_admin" | "proxy_admin_viewer")
        ),
    }
}

async fn endpoint_response(
    endpoint: Endpoint,
    tables: Option<&dyn OrganizationMemberStore>,
    store: &MemoryMemberStore,
    caller: &MemberCaller,
    request: &Json,
) -> Result<Response, Box<HelperError>> {
    let defaults = MemberDefaults {
        settings: MemberRowWriteSettings::default(),
        params: None,
    };
    let response = match endpoint {
        Endpoint::Add => {
            let parsed = OrganizationMemberAddRequest::from_value(request).or_value_error()?;
            let context = AddContext {
                store: tables,
                access: store,
                caller,
                defaults: &defaults,
            };
            add_response(add_members(&context, &parsed).await)
        }
        Endpoint::Update => {
            let parsed = OrganizationMemberUpdateRequest::from_value(request).or_value_error()?;
            let context = UpdateContext {
                store: tables,
                access: store,
                caller,
                budget: store,
            };
            update_response(update_members(&context, &parsed).await)
        }
        Endpoint::Delete => {
            let parsed = OrganizationMemberDeleteRequest::from_value(request).or_value_error()?;
            let context = DeleteContext {
                store: tables,
                access: store,
                caller,
            };
            delete_response(delete_members(&context, &parsed).await)
        }
    };
    Ok(response)
}

fn state_of(store: &MemoryMemberStore) -> Value {
    let snapshot = store.snapshot();
    let users: Vec<LiteLLMUserTable> = snapshot.users;
    let memberships: Vec<DeletedMembership> =
        snapshot.memberships.iter().map(member_state).collect();
    let budgets: Vec<StateBudget> = snapshot.budgets.iter().map(StateBudget::from).collect();
    json!({ "users": users, "memberships": memberships, "budgets": budgets })
}

fn member_state(row: &OrganizationMembership) -> DeletedMembership {
    DeletedMembership {
        user_id: row.user_id.clone(),
        organization_id: row.organization_id.clone(),
        user_role: row.user_role.clone(),
        spend: row.spend,
        budget_id: row.budget_id.clone(),
        created_at: row.created_at,
        updated_at: row.updated_at,
        user: None,
        organization: None,
        litellm_budget_table: None,
    }
}

#[derive(Serialize)]
struct StateBudget {
    budget_id: Option<String>,
    #[serde(serialize_with = "rust_decimal::serde::float_option::serialize")]
    soft_budget: Option<Decimal>,
    #[serde(serialize_with = "rust_decimal::serde::float_option::serialize")]
    max_budget: Option<Decimal>,
    max_parallel_requests: Option<i64>,
    tpm_limit: Option<i64>,
    rpm_limit: Option<i64>,
    tpd_limit: Option<i64>,
    model_max_budget: Option<BTreeMap<String, JsonData>>,
    budget_duration: Option<String>,
    allowed_models: Option<Vec<String>>,
    #[serde(serialize_with = "rust_decimal::serde::float_option::serialize")]
    temp_budget_increase: Option<Decimal>,
    temp_budget_expiry: Option<Timestamp>,
}

impl From<&LiteLLMBudgetTable> for StateBudget {
    fn from(budget: &LiteLLMBudgetTable) -> Self {
        Self {
            budget_id: budget.budget_id.clone(),
            soft_budget: budget.soft_budget,
            max_budget: budget.max_budget,
            max_parallel_requests: budget.max_parallel_requests,
            tpm_limit: budget.tpm_limit,
            rpm_limit: budget.rpm_limit,
            tpd_limit: budget.tpd_limit,
            model_max_budget: budget.model_max_budget.clone(),
            budget_duration: budget.budget_duration.clone(),
            allowed_models: budget.allowed_models.clone(),
            temp_budget_increase: budget.temp_budget_increase,
            temp_budget_expiry: budget.temp_budget_expiry,
        }
    }
}
