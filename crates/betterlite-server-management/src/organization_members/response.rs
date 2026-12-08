use std::collections::BTreeMap;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_db::budget_permission_rows::{
    JsonData, LiteLLMBudgetTable, OrganizationMembership, ProjectedUserEmail, Timestamp,
};
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use rust_decimal::Decimal;
use serde::Serialize;

use crate::member_request_contracts::MemberContractError;
use crate::organization_members::error::{MemberError, NO_ACCESS_DETAIL};
use crate::organization_members::service::AddedMembers;
use crate::organization_members::store::DeletedMembership;

// LiteLLM_BudgetTable: amounts are floats there, so they serialize as Python floats, not JSON integers
#[derive(Serialize)]
struct BudgetTableResponse {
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

// LiteLLM_OrganizationMembershipTable: the row plus the relations the final read includes
#[derive(Serialize)]
struct MembershipResponse {
    user_id: String,
    organization_id: String,
    user_role: Option<String>,
    #[serde(serialize_with = "rust_decimal::serde::float::serialize")]
    spend: Decimal,
    budget_id: Option<String>,
    created_at: Timestamp,
    updated_at: Timestamp,
    user: Option<JsonData>,
    litellm_budget_table: Option<BudgetTableResponse>,
    user_email: Option<ProjectedUserEmail>,
}

#[derive(Serialize)]
struct AddResponse {
    organization_id: String,
    updated_users: Vec<LiteLLMUserTable>,
    // ast-grep-ignore: no-long-names - the LiteLLM add response field name
    updated_organization_memberships: Vec<MembershipResponse>,
}

#[derive(Serialize)]
struct DetailBody<T> {
    detail: T,
}

#[derive(Serialize)]
struct ErrorDetail {
    error: String,
}

#[derive(Serialize)]
struct InternalMessage {
    message: &'static str,
    #[serde(rename = "type")]
    error_type: &'static str,
}

#[derive(Serialize)]
struct InternalBody {
    error: InternalMessage,
}

impl From<&LiteLLMBudgetTable> for BudgetTableResponse {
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

impl From<&OrganizationMembership> for MembershipResponse {
    fn from(row: &OrganizationMembership) -> Self {
        Self {
            user_id: row.user_id.clone(),
            organization_id: row.organization_id.clone(),
            user_role: row.user_role.clone(),
            spend: row.spend,
            budget_id: row.budget_id.clone(),
            created_at: row.created_at,
            updated_at: row.updated_at,
            user: row.user.clone(),
            litellm_budget_table: row
                .litellm_budget_table
                .as_ref()
                .map(BudgetTableResponse::from),
            user_email: row.user_email.clone(),
        }
    }
}

pub fn internal_error() -> Response {
    let body = InternalBody {
        error: InternalMessage {
            message: "Internal server error",
            error_type: "internal_server_error",
        },
    };
    (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
}

fn detail_object(status: StatusCode, message: String) -> Response {
    let body = DetailBody {
        detail: ErrorDetail { error: message },
    };
    (status, Json(body)).into_response()
}

// The add handler's own error block: every failure is a ProxyException envelope with param "None"
fn auth_envelope(status: StatusCode, message: String) -> Response {
    let body = ErrorResponse {
        error: ErrorObject {
            message,
            error_type: WireField::Text(String::from("auth_error")),
            param: WireField::MISSING,
            code: WireField::Text(status.as_u16().to_string()),
        },
    };
    (status, Json(body)).into_response()
}

fn add_failure(error: MemberError) -> Response {
    match error {
        MemberError::AccessDenied => {
            auth_envelope(StatusCode::FORBIDDEN, NO_ACCESS_DETAIL.to_owned())
        }
        MemberError::OrganizationNotFound(organization_id) => auth_envelope(
            StatusCode::NOT_FOUND,
            format!("Organization not found for organization_id={organization_id}"),
        ),
        MemberError::DatabaseNotConnected => auth_envelope(
            StatusCode::INTERNAL_SERVER_ERROR,
            String::from("No db connected"),
        ),
        other @ (MemberError::AccessUnavailable
        | MemberError::MultipleEmailUsers
        | MemberError::EmailLookup { .. }
        | MemberError::EmailUserMissing(_)
        | MemberError::MembershipLookup { .. }
        | MemberError::MemberMissing(_)
        | MemberError::FinalMemberMissing { .. }
        | MemberError::GlobalAdminProtected
        | MemberError::UserObjectMissing { .. }
        | MemberError::UserMissing { .. }
        | MemberError::Defaults(_)
        | MemberError::Storage(_)
        | MemberError::Budget(_)) => auth_envelope(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Authentication Error, {other}"),
        ),
    }
}

pub fn add_response(result: Result<AddedMembers, MemberError>) -> Response {
    match result {
        Ok(added) => Json(AddResponse {
            organization_id: added.organization_id,
            updated_users: added.users,
            // ast-grep-ignore: no-long-names - the LiteLLM add response field name
            updated_organization_memberships: added
                .memberships
                .iter()
                .map(MembershipResponse::from)
                .collect(),
        })
        .into_response(),
        Err(error) => add_failure(error),
    }
}

// The update and delete handlers keep HTTPException's own shapes and rethrow everything else
fn member_failure(error: MemberError) -> Response {
    match error {
        MemberError::DatabaseNotConnected => detail_object(
            StatusCode::INTERNAL_SERVER_ERROR,
            CommonProxyErrors::DbNotConnectedError.as_str().to_owned(),
        ),
        MemberError::AccessDenied => (
            StatusCode::FORBIDDEN,
            Json(DetailBody {
                detail: NO_ACCESS_DETAIL,
            }),
        )
            .into_response(),
        found @ (MemberError::OrganizationNotFound(_)
        | MemberError::EmailUserMissing(_)
        | MemberError::MembershipLookup { .. }
        | MemberError::FinalMemberMissing { .. }) => {
            detail_object(StatusCode::BAD_REQUEST, found.to_string())
        }
        found @ MemberError::MemberMissing(_) => {
            detail_object(StatusCode::NOT_FOUND, found.to_string())
        }
        found @ MemberError::GlobalAdminProtected => {
            detail_object(StatusCode::FORBIDDEN, found.to_string())
        }
        MemberError::Budget(response) => *response,
        MemberError::AccessUnavailable
        | MemberError::MultipleEmailUsers
        | MemberError::EmailLookup { .. }
        | MemberError::UserObjectMissing { .. }
        | MemberError::UserMissing { .. }
        | MemberError::Defaults(_)
        | MemberError::Storage(_) => internal_error(),
    }
}

pub fn update_response(result: Result<OrganizationMembership, MemberError>) -> Response {
    match result {
        Ok(row) => Json(MembershipResponse::from(&row)).into_response(),
        Err(error) => member_failure(error),
    }
}

pub fn delete_response(result: Result<DeletedMembership, MemberError>) -> Response {
    match result {
        Ok(row) => Json(row).into_response(),
        Err(error) => member_failure(error),
    }
}

// ast-grep-ignore: no-one-line-functions - the decode failure answers in one call
pub fn unprocessable(error: &MemberContractError) -> Response {
    detail_object(StatusCode::UNPROCESSABLE_ENTITY, error.to_string())
}
