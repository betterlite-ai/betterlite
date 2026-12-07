use super::error::CustomerReadError;
use super::scope::customer_daily_activity_is_admin;
use super::store::CustomerReadStore;
use crate::customer_create::rows::CustomerResponse;

// end_user_info has no caller-specific check: any authenticated key reaches the lookup.
pub async fn end_user_info<S>(
    database: Option<&S>,
    end_user_id: &str,
) -> Result<CustomerResponse, CustomerReadError>
where
    S: CustomerReadStore + ?Sized + Sync,
{
    let Some(store) = database else {
        return Err(CustomerReadError::DatabaseNotConnected { status: 500 });
    };
    let found = store.find_customer(end_user_id).await?;
    found.ok_or_else(|| CustomerReadError::MissingEndUser {
        end_user_id: end_user_id.to_owned(),
    })
}

// The role check comes before database availability, and a missing database here is a 400, not info's 500.
pub async fn list_end_users<S>(
    database: Option<&S>,
    role: Option<&str>,
) -> Result<Vec<CustomerResponse>, CustomerReadError>
where
    S: CustomerReadStore + ?Sized + Sync,
{
    if !customer_daily_activity_is_admin(role) {
        return Err(CustomerReadError::AdminOnly {
            role: role.unwrap_or("None").to_owned(),
        });
    }
    let Some(store) = database else {
        return Err(CustomerReadError::DatabaseNotConnected { status: 400 });
    };
    Ok(store.list_customers().await?)
}
