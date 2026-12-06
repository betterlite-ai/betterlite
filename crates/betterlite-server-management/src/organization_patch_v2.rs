pub mod error;
pub mod http;
pub mod projection;
pub mod request;
pub mod response;
pub mod state;
pub mod store;

mod tests;

use std::collections::BTreeMap;

use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_user_lookup::ports::{BudgetResetCalculator, PortError};
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_core::budget_reset::compute_budget_reset_at;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::key_user_writes::json_text::{SerdeJsonEncoder, jsonify_object};
use betterlite_db::postgres_store::session::PostgresStore;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;

use crate::member_request_contracts::organization::{
    OrganizationTableWithMembers, OrganizationUpdateRequestV2,
};
// ast-grep-ignore: no-long-names
use crate::object_permissions::prepare::{PreparedUpsert, prepare_object_permission_upsert};

use self::error::PatchError;
use self::projection::{PermissionChange, project};
use self::request::validate;
use self::state::OrganizationPatchState;
use self::store::{ExistingOrganization, PatchWrite, find_organization};

// LiteLLM's update_organization_v2: validate, authorize, prepare, then three writes in one transaction
pub async fn update_organization_v2(
    state: &OrganizationPatchState,
    principal: &Principal,
    organization_id: &str,
    request: &OrganizationUpdateRequestV2,
) -> Result<OrganizationTableWithMembers, PatchError> {
    let Some(store) = state.database.as_deref() else {
        return Err(PatchError::DatabaseNotConnected);
    };
    let caller = state.access.caller(principal)?;
    let Some(user_id) = caller.user_id.as_deref() else {
        return Err(PatchError::ActorMissing);
    };
    validate(state, request)?;
    state.access.verify(organization_id, &caller, store).await?;
    let existing = find_organization(store, organization_id)
        .await?
        .ok_or_else(|| PatchError::OrganizationNotFound {
            organization_id: organization_id.to_owned(),
        })?;
    let projection = project(request)?;
    let prepared = prepare_permission(&projection.permission, &existing, store).await?;
    let organization_write = organization_write(
        projection.organization_updates,
        &projection.permission,
        prepared
            .as_ref()
            .map(|prepared| prepared.object_permission_id.clone()),
        user_id,
    );
    let budget_write = budget_write(state, &projection.budget_updates, user_id)?;
    let write = PatchWrite {
        organization_id: organization_id.to_owned(),
        permission_record: prepared.map(|prepared| prepared.record),
        budget_id: existing.budget_id,
        budget_write,
        organization_write,
    };
    let raw = state.writes.apply(store, &write).await?;
    response::assemble(raw)
}

// B816's read-and-merge runs before the transaction, so a rolled-back patch leaves no permission change
async fn prepare_permission(
    permission: &PermissionChange,
    existing: &ExistingOrganization,
    store: &PostgresStore,
) -> Result<Option<PreparedUpsert>, PatchError> {
    let PermissionChange::Upsert(fields) = permission else {
        return Ok(None);
    };
    let availability = Availability::default();
    let prisma = PrismaClient {
        writer: store,
        reader: store,
        availability: &availability,
    };
    // ast-grep-ignore: no-long-names
    let prepared = prepare_object_permission_upsert(
        fields,
        existing.object_permission_id.as_deref(),
        prisma,
        &[],
    )
    .await?;
    Ok(Some(prepared))
}

// jsonify_object runs over the org columns, the permission link and the actor, exactly as LiteLLM writes them
fn organization_write(
    mut updates: BTreeMap<String, JsonData>,
    permission: &PermissionChange,
    prepared_id: Option<String>,
    user_id: &str,
) -> BTreeMap<String, JsonData> {
    let permission_link = match prepared_id {
        Some(object_permission_id) => Some(JsonData::String(object_permission_id)),
        None if matches!(permission, PermissionChange::Cleared) => Some(JsonData::Null),
        None => None,
    };
    if let Some(link) = permission_link {
        updates.insert(String::from("object_permission_id"), link);
    }
    updates.insert(
        String::from("updated_by"),
        JsonData::String(user_id.to_owned()),
    );
    jsonify_object(&updates, &SerdeJsonEncoder)
}

// build_budget_write_data plus jsonify_object: a sent duration recomputes budget_reset_at, the actor rides along
fn budget_write(
    state: &OrganizationPatchState,
    updates: &BTreeMap<String, JsonData>,
    updated_by: &str,
) -> Result<Option<BTreeMap<String, JsonData>>, PatchError> {
    if updates.is_empty() {
        return Ok(None);
    }
    let reset = ClockReset {
        settings: &state.budget_reset,
        now: state.clock.now(),
        database: &state.timezone_database,
    };
    let data = budget_write_data(updates, updated_by, &reset)?;
    Ok(Some(jsonify_object(&data, &SerdeJsonEncoder)))
}

fn budget_write_data(
    updates: &BTreeMap<String, JsonData>,
    updated_by: &str,
    reset: &dyn BudgetResetCalculator,
) -> Result<BTreeMap<String, JsonData>, PatchError> {
    let mut data = updates.clone();
    if let Some(duration) = updates.get("budget_duration") {
        let reset_at = match duration {
            JsonData::String(text) => reset_value(reset.reset_time(text)?)?,
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::Array(_)
            | JsonData::Object(_) => JsonData::Null,
        };
        data.insert(String::from("budget_reset_at"), reset_at);
    }
    data.insert(
        String::from("updated_by"),
        JsonData::String(updated_by.to_owned()),
    );
    Ok(data)
}

fn reset_value(timestamp: Timestamp) -> Result<JsonData, PatchError> {
    let text = serde_json::to_string(&timestamp)?;
    let value: JsonData = serde_json::from_str(&text)?;
    if matches!(value, JsonData::String(_)) {
        return Ok(value);
    }
    Err(PatchError::ResetValue)
}

struct ClockReset<'state> {
    settings: &'state BudgetResetSettings,
    now: DateTime<Utc>,
    database: &'state TimeZoneDatabase,
}

impl BudgetResetCalculator for ClockReset<'_> {
    fn reset_time(&self, budget_duration: &str) -> Result<Timestamp, PortError> {
        compute_budget_reset_at(budget_duration, self.settings, self.now, self.database)
            .map(|reset| Timestamp::Naive(reset.instant.naive_utc()))
            .map_err(PortError::from_error)
    }
}
