use std::collections::{BTreeMap, BTreeSet};
use std::slice;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_logging::analytics::python::repr;

use crate::customer_create::cache::{EndUserCacheEviction, end_user_cache_keys};
use crate::customer_create::rows::{CustomerResponse, DeleteCustomersResponse};

use super::error::{CustomerDeleteError, CustomerUpdateError};
use super::records::{DeleteCustomerRequest, UpdateCustomerRequest};
use super::store::{CustomerUpdateStore, ExistingCustomer};

// LiteLLM_BudgetTable.model_fields minus budget_id, which the customer row links instead.
const BUDGET_FIELDS: [&str; 11] = [
    "soft_budget",
    "max_budget",
    "max_parallel_requests",
    "tpm_limit",
    "rpm_limit",
    "tpd_limit",
    "model_max_budget",
    "budget_duration",
    "allowed_models",
    "temp_budget_increase",
    "temp_budget_expiry",
];

// update_end_user's write order: pre-read, partition, permission, budget, residual pop, customer row, eviction.
pub async fn update_customer(
    request: &UpdateCustomerRequest,
    store: &dyn CustomerUpdateStore,
    cache: &dyn EndUserCacheEviction,
    caller_id: Option<&str>,
) -> Result<CustomerResponse, CustomerUpdateError> {
    let mut retained = request.retained_fields()?;
    let Some(existing) = store.find_customer(&request.user_id).await? else {
        return Err(CustomerUpdateError::MissingCustomer {
            user_id: request.user_id.clone(),
        });
    };
    let (budget_data, mut customer_data) = partition(&retained);
    store
        .apply_object_permission(
            &mut retained,
            existing.object_permission_id.as_deref(),
            &mut customer_data,
        )
        .await?;
    if !budget_data.is_empty() {
        write_budget(store, &existing, budget_data, &mut customer_data, caller_id).await?;
    }
    warn_residual_grant(&mut customer_data);
    write_customer(store, request.user_id.as_str(), customer_data).await?;
    let keys = end_user_cache_keys(slice::from_ref(&request.user_id));
    cache.evict(&keys).await?;
    Ok(store.project_customer(&request.user_id).await?)
}

// The budget branch update_end_user takes: update the linked row or create one with the caller as actor.
async fn write_budget(
    store: &dyn CustomerUpdateStore,
    existing: &ExistingCustomer,
    budget_data: BTreeMap<String, JsonData>,
    customer_data: &mut BTreeMap<String, JsonData>,
    caller_id: Option<&str>,
) -> Result<(), CustomerUpdateError> {
    let Some(budget_id) = existing.budget_id.as_deref() else {
        let actor = caller_id.unwrap_or(LITELLM_PROXY_ADMIN_NAME);
        let mut data = budget_data;
        data.insert("created_by".to_owned(), JsonData::String(actor.to_owned()));
        data.insert("updated_by".to_owned(), JsonData::String(actor.to_owned()));
        let created = store.create_budget(data).await?;
        customer_data.insert("budget_id".to_owned(), JsonData::String(created));
        return Ok(());
    };
    store.update_budget(budget_id, budget_data).await?;
    Ok(())
}

// The row write runs the empty user_id check after the budget write, as update_end_user does.
async fn write_customer(
    store: &dyn CustomerUpdateStore,
    user_id: &str,
    mut customer_data: BTreeMap<String, JsonData>,
) -> Result<(), CustomerUpdateError> {
    if user_id.is_empty() {
        return Err(CustomerUpdateError::EmptyUserId {
            user_id: user_id.to_owned(),
        });
    }
    customer_data.insert("user_id".to_owned(), JsonData::String(user_id.to_owned()));
    let updated = store.update_customer(user_id, customer_data).await?;
    if updated.is_none() {
        return Err(CustomerUpdateError::MissingUpdateResult {
            user_id: user_id.to_owned(),
        });
    }
    Ok(())
}

// The partition loop: budget_id links the customer, budget model fields go to the budget, the rest to the row.
fn partition(
    retained: &BTreeMap<String, JsonData>,
) -> (BTreeMap<String, JsonData>, BTreeMap<String, JsonData>) {
    let mut budget_data = BTreeMap::new();
    let mut customer_data = BTreeMap::new();
    for (name, value) in retained {
        if name == "budget_id" {
            customer_data.insert(name.clone(), value.clone());
        } else if BUDGET_FIELDS.contains(&name.as_str()) {
            budget_data.insert(name.clone(), value.clone());
        } else {
            customer_data.insert(name.clone(), value.clone());
        }
    }
    (budget_data, customer_data)
}

// The helper converts object_permission_id but leaves the grant the partition stored, which the row must not carry.
fn warn_residual_grant(customer_data: &mut BTreeMap<String, JsonData>) {
    let Some(residue) = customer_data.get("object_permission").cloned() else {
        return;
    };
    tracing::warn!("object_permission still in update_end_user_table_data: {residue:?}");
    customer_data.remove("object_permission");
}

// delete_end_user: DB check, existence precheck, delete, eviction, then the request list as Python str().
pub async fn delete_customers(
    request: &DeleteCustomerRequest,
    store: &dyn CustomerUpdateStore,
    cache: &dyn EndUserCacheEviction,
) -> Result<DeleteCustomersResponse, CustomerDeleteError> {
    if request.user_ids.is_empty() {
        let user_ids = repr(&request.user_ids)?;
        return Err(CustomerDeleteError::EmptyUserIds { user_ids });
    }
    let existing = store.find_existing_ids(&request.user_ids).await?;
    let known = existing
        .iter()
        .map(String::as_str)
        .collect::<BTreeSet<&str>>();
    let missing = request
        .user_ids
        .iter()
        .filter(|user_id| !known.contains(user_id.as_str()))
        .map(String::as_str)
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        return Err(CustomerDeleteError::MissingCustomers {
            user_ids: missing.join(", "),
        });
    }
    let deleted = store.delete_customers(&request.user_ids).await?;
    cache.evict(&end_user_cache_keys(&request.user_ids)).await?;
    let message = format!(
        "Successfully deleted customers with ids: {}",
        repr(&request.user_ids)?
    );
    let deleted_customers = i64::try_from(deleted).map_err(|_error| CustomerDeleteError::Count)?;
    Ok(DeleteCustomersResponse {
        deleted_customers,
        message,
    })
}
