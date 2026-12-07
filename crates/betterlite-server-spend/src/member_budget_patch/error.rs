use std::convert::Infallible;

use betterlite_core::duration::error::DurationError;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_server_management::proxy_request_contracts::ContractError;

use crate::budget_api::error::BudgetApiError;

#[derive(Debug, thiserror::Error)]
pub enum MemberBudgetError {
    #[error("the budget repository is unavailable")]
    Access(#[source] DbError<Infallible>),
    #[error("the budget table operation failed")]
    Table(#[source] TableError),
    #[error("the budget statement failed")]
    Query(#[source] tokio_postgres::Error),
    #[error("the budget row could not be decoded")]
    Decode(#[source] serde_json::Error),
    #[error("the budget row could not be encoded")]
    Encode(#[source] serde_json::Error),
    #[error("the budget row does not exist")]
    MissingRow,
    #[error("the budget reset time could not be computed")]
    Reset(#[source] DurationError),
    #[error("the budget request did not validate")]
    InvalidBudget(#[source] serde_json::Error),
    #[error("the {field} value did not have the request's type")]
    Field {
        field: &'static str,
        #[source]
        source: serde_json::Error,
    },
    #[error("the budget update failed")]
    Budget(#[from] BudgetApiError),
    #[error(transparent)]
    Contract(#[from] ContractError),
}
