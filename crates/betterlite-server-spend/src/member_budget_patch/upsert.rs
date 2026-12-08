use std::collections::{BTreeMap, BTreeSet};

use betterlite_db::budget_permission_rows::JsonData;

use crate::budget_api::values::BudgetResetClock;
use crate::member_budget_patch::error::MemberBudgetError;
use crate::member_budget_patch::patch::{
    BUDGET_LIMIT_FIELDS, BUDGET_RESET_AT, BudgetLimitValue as _, BudgetPatch, TEMP_BUDGET_FIELDS,
    has_meaningful_budget_limit, reset_value,
};
use crate::member_budget_patch::ports::BudgetWriteTx;
use crate::member_budget_patch::record::BudgetRecord;

// The membership row a patch lands on and the shared rows it must not mutate.
pub struct MembershipTarget<'target> {
    pub team_id: &'target str,
    pub user_id: &'target str,
    pub existing_budget_id: Option<&'target str>,
    pub team_default_budget_id: Option<&'target str>,
    pub shared_budget_ids: &'target BTreeSet<String>,
}

impl MembershipTarget<'_> {
    // A non-null id equal to the team default or a caller-counted shared id is cloned, never written.
    #[must_use]
    pub fn is_shared(&self) -> bool {
        let Some(existing) = self.existing_budget_id else {
            return false;
        };
        self.team_default_budget_id == Some(existing) || self.shared_budget_ids.contains(existing)
    }
}

fn is_temp_only(write_data: &BudgetPatch) -> bool {
    write_data
        .keys()
        .all(|key| TEMP_BUDGET_FIELDS.contains(&key.as_str()))
}

// The patch plus the reset window a sent budget_duration starts or clears, computed before any read.
fn write_data_for(
    patch: &BudgetPatch,
    clock: &BudgetResetClock<'_>,
) -> Result<BudgetPatch, MemberBudgetError> {
    let mut write_data = patch.clone();
    let Some(duration) = patch.get("budget_duration") else {
        return Ok(write_data);
    };
    let reset = match duration {
        JsonData::String(text) => reset_value(text, clock)?,
        JsonData::Null
        | JsonData::Bool(_)
        | JsonData::Number(_)
        | JsonData::Array(_)
        | JsonData::Object(_) => JsonData::Null,
    };
    write_data.insert(BUDGET_RESET_AT.to_owned(), reset);
    Ok(write_data)
}

async fn disconnect(
    tx: &dyn BudgetWriteTx,
    target: &MembershipTarget<'_>,
) -> Result<(), MemberBudgetError> {
    tx.disconnect_membership(target.user_id, target.team_id)
        .await
}

// A private row is read, merged and updated in place; a merge with no limit left disconnects instead.
async fn private_write(
    tx: &dyn BudgetWriteTx,
    target: &MembershipTarget<'_>,
    actor: &str,
    write_data: &BudgetPatch,
    existing_budget_id: &str,
) -> Result<(), MemberBudgetError> {
    let existing = tx.find_unique(existing_budget_id).await?;
    let mut merged: BudgetPatch = existing
        .as_ref()
        .map_or_else(BTreeMap::new, BudgetRecord::values);
    merged.extend(write_data.clone());
    if !has_meaningful_budget_limit(&merged) {
        return disconnect(tx, target).await;
    }
    let mut update = write_data.clone();
    update.insert("updated_by".to_owned(), JsonData::String(actor.to_owned()));
    tx.update(existing_budget_id, update).await
}

// The values a new row starts with: the actors, then only the source's set limits, then the patch.
fn create_values(
    actor: &str,
    source: Option<&BudgetRecord>,
    write_data: &BudgetPatch,
) -> BudgetPatch {
    let mut create_data = BudgetPatch::new();
    create_data.insert("created_by".to_owned(), JsonData::String(actor.to_owned()));
    create_data.insert("updated_by".to_owned(), JsonData::String(actor.to_owned()));
    if let Some(source_row) = source {
        let values = source_row.values();
        for field in BUDGET_LIMIT_FIELDS {
            if let Some(value) = values.get(field)
                && value.is_set_budget_value()
            {
                create_data.insert(field.to_owned(), value.clone());
            }
        }
    }
    create_data.extend(write_data.clone());
    create_data
}

// An inherited window survives an edit that did not send a duration; a null reset is never created.
fn carry_window(
    create_data: &mut BudgetPatch,
    source: Option<&BudgetRecord>,
    write_data: &BudgetPatch,
) {
    let carried = if write_data.contains_key("budget_duration") {
        None
    } else {
        source.and_then(BudgetRecord::reset_value)
    };
    if let Some(reset) = carried {
        create_data.insert(BUDGET_RESET_AT.to_owned(), reset);
    }
    if matches!(create_data.get(BUDGET_RESET_AT), Some(JsonData::Null)) {
        create_data.remove(BUDGET_RESET_AT);
    }
}

// Shared and new members get a fresh row: a default's live limits are copied, never written in place.
async fn create_and_link(
    tx: &dyn BudgetWriteTx,
    target: &MembershipTarget<'_>,
    actor: &str,
    write_data: &BudgetPatch,
    source_wanted: bool,
) -> Result<(), MemberBudgetError> {
    let source = match (source_wanted, target.existing_budget_id) {
        (true, Some(budget_id)) => tx.find_unique(budget_id).await?,
        (true, None) | (false, _) => None,
    };
    let mut create_data = create_values(actor, source.as_ref(), write_data);
    carry_window(&mut create_data, source.as_ref(), write_data);
    if !has_meaningful_budget_limit(&create_data) {
        if target.existing_budget_id.is_some() && !is_temp_only(write_data) {
            return disconnect(tx, target).await;
        }
        return Ok(());
    }
    let created = tx.create(create_data).await?;
    tx.connect_membership(target.user_id, target.team_id, &created.budget_id)
        .await
}

// _upsert_budget_and_membership: apply a merge patch to the member's budget through the caller's transaction.
pub async fn upsert_budget_and_membership(
    tx: &dyn BudgetWriteTx,
    target: &MembershipTarget<'_>,
    actor: &str,
    patch: &BudgetPatch,
    clock: &BudgetResetClock<'_>,
) -> Result<(), MemberBudgetError> {
    if patch.is_empty() {
        return Ok(());
    }
    let write_data = write_data_for(patch, clock)?;
    if let Some(existing_budget_id) = target.existing_budget_id
        && !target.is_shared()
    {
        return private_write(tx, target, actor, &write_data, existing_budget_id).await;
    }
    let source_wanted = target.is_shared() && !is_temp_only(&write_data);
    create_and_link(tx, target, actor, &write_data, source_wanted).await
}
