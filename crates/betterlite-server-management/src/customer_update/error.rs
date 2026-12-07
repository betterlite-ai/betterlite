use betterlite_logging::analytics::python::FormatError;
use betterlite_server_base::key_fields::error::DecodeError;
use thiserror::Error;

use crate::customer_create::error::{CacheEvictionError, StoreError};
use crate::object_permissions::error::ObjectPermissionError;

// update_end_user's failures, with the messages LiteLLM's ValueError and ProxyException carry.
#[derive(Debug, Error)]
pub enum CustomerUpdateError {
    #[error("Not connected to DB!")]
    DbNotConnected,
    #[error("End User Id={user_id} does not exist in db")]
    MissingCustomer { user_id: String },
    #[error("user_id is required, passed user_id = {user_id}")]
    EmptyUserId { user_id: String },
    #[error("Failed updating customer data. User ID does not exist passed user_id={user_id}")]
    MissingUpdateResult { user_id: String },
    #[error(transparent)]
    Permission(#[from] ObjectPermissionError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Cache(#[from] CacheEvictionError),
    #[error("the customer update could not be encoded")]
    Encoding(#[from] DecodeError),
}

// delete_end_user's failures, with the same split between ProxyException and ValueError.
#[derive(Debug, Error)]
pub enum CustomerDeleteError {
    #[error("Not connected to DB!")]
    DbNotConnected,
    #[error("user_id is required, passed user_id = {user_ids}")]
    EmptyUserIds { user_ids: String },
    #[error("End User Id(s)={user_ids} do not exist in db")]
    MissingCustomers { user_ids: String },
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Cache(#[from] CacheEvictionError),
    #[error("the customer ids could not be formatted")]
    Format(#[from] FormatError),
    #[error("the deleted customer count does not fit the response")]
    Count,
}
