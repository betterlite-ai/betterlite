use std::collections::BTreeMap;
use std::slice;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;

use crate::proxy_request_contracts::customer::NewCustomerRequest;

use super::budget::{BudgetContext, insert_optional, new_budget_request};
use super::cache::{EndUserCacheEviction, end_user_cache_keys};
use super::error::{BlockError, CustomerCreateError};
use super::rows::CustomerResponse;
use super::store::{CustomerStore, permission_value};

pub const UNBLOCK_EFFECT: &str = "Blocked user check was never set. This call has no effect.";

pub struct RouterModels<'names> {
    pub configured: bool,
    pub names: &'names [String],
}

pub struct CreateContext<'context> {
    pub caller_id: Option<&'context str>,
    pub router: RouterModels<'context>,
    pub budget: BudgetContext<'context>,
}

// The write order LiteLLM uses: default model, budget, customer columns, B816, insert, then cache eviction.
pub async fn create_customer(
    request: &NewCustomerRequest,
    store: &dyn CustomerStore,
    cache: &dyn EndUserCacheEviction,
    context: &CreateContext<'_>,
) -> Result<CustomerResponse, CustomerCreateError> {
    check_default_model(request.default_model.as_deref(), &context.router)?;
    let mut data = BTreeMap::new();
    attach_budget(
        request,
        store,
        &context.budget,
        context.caller_id,
        &mut data,
    )
    .await?;
    data.extend(customer_fields(request)?);
    store.set_object_permission(&mut data).await?;
    warn_residue(&mut data);
    let customer = create_end_user(request, store, data).await?;
    let keys = end_user_cache_keys(slice::from_ref(&request.user_id));
    cache.evict(&keys).await?;
    Ok(customer)
}

async fn attach_budget(
    request: &NewCustomerRequest,
    store: &dyn CustomerStore,
    context: &BudgetContext<'_>,
    caller_id: Option<&str>,
    data: &mut BTreeMap<String, JsonData>,
) -> Result<(), CustomerCreateError> {
    let Some(plan) = new_budget_request(&request.budget, context)? else {
        if let Some(budget_id) = &request.budget_id {
            data.insert("budget_id".to_owned(), JsonData::String(budget_id.clone()));
        }
        return Ok(());
    };
    let actor = caller_id.unwrap_or(LITELLM_PROXY_ADMIN_NAME);
    let mut budget = plan.data;
    budget.insert("created_by".to_owned(), JsonData::String(actor.to_owned()));
    budget.insert("updated_by".to_owned(), JsonData::String(actor.to_owned()));
    let budget_id = store
        .create_budget(budget)
        .await
        .map_err(CustomerCreateError::BudgetCreate)?;
    data.insert("budget_id".to_owned(), JsonData::String(budget_id));
    Ok(())
}

fn check_default_model(
    model: Option<&str>,
    router: &RouterModels<'_>,
) -> Result<(), CustomerCreateError> {
    let Some(requested) = model else {
        return Ok(());
    };
    if !router.configured {
        return Err(CustomerCreateError::NoRouter);
    }
    if router.names.iter().any(|name| name == requested) {
        return Ok(());
    }
    Err(CustomerCreateError::UnknownDefaultModel {
        model: requested.to_owned(),
        names: router.names.to_vec(),
    })
}

// data.dict(exclude_none=True) minus the budget model's own fields, which only the attach step may set.
fn customer_fields(
    request: &NewCustomerRequest,
) -> Result<BTreeMap<String, JsonData>, CustomerCreateError> {
    let mut fields = BTreeMap::new();
    fields.insert(
        "user_id".to_owned(),
        JsonData::String(request.user_id.clone()),
    );
    insert_optional(&mut fields, "alias", request.alias.as_ref())?;
    fields.insert("blocked".to_owned(), JsonData::Bool(request.blocked));
    insert_optional(&mut fields, "spend", request.spend.as_ref())?;
    insert_optional(
        &mut fields,
        "allowed_model_region",
        request.allowed_model_region.as_ref(),
    )?;
    insert_optional(&mut fields, "default_model", request.default_model.as_ref())?;
    if let Some(permission) = &request.object_permission {
        fields.insert(
            "object_permission".to_owned(),
            permission_value(permission)?,
        );
    }
    Ok(fields)
}

async fn create_end_user(
    request: &NewCustomerRequest,
    store: &dyn CustomerStore,
    data: BTreeMap<String, JsonData>,
) -> Result<CustomerResponse, CustomerCreateError> {
    match store.create_end_user(data).await {
        Ok(response) => Ok(response),
        Err(error) if error.is_duplicate_user_id() => Err(CustomerCreateError::Duplicate {
            user_id: request.user_id.clone(),
        }),
        Err(error) => Err(CustomerCreateError::Store(error)),
    }
}

// _set_object_permission can leave the key behind; the insert must never carry it.
fn warn_residue(data: &mut BTreeMap<String, JsonData>) {
    let Some(residue) = data.get("object_permission").cloned() else {
        return;
    };
    tracing::warn!(
        "object_permission still in new_end_user_obj after _set_object_permission: {residue:?}"
    );
    data.remove("object_permission");
}

// block_user: each id upserts in order, then every id and the registry are evicted together.
pub async fn block_customers(
    user_ids: &[String],
    store: &dyn CustomerStore,
    cache: &dyn EndUserCacheEviction,
) -> Result<Vec<LiteLLMEndUserTable>, BlockError> {
    let mut records = Vec::with_capacity(user_ids.len());
    for user_id in user_ids {
        records.push(store.upsert_blocked(user_id).await?);
    }
    cache.evict(&end_user_cache_keys(user_ids)).await?;
    Ok(records)
}

// unblock_user raises before any database read: the enterprise hook import is unconditional in the MIT tree.
#[must_use]
pub fn unblock_error_message() -> String {
    format!(
        "{UNBLOCK_EFFECT}{}",
        CommonProxyErrors::MissingEnterprisePackageDocker.as_str()
    )
}
