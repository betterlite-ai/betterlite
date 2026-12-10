use super::slot::SlotPatchStore;
use crate::model_capability_slot::SlotGrant;
use std::fmt::Display;
use std::sync::Mutex;

use betterlite_auth::user_roles::UserRole;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::team_access::caller::TeamCaller;
use chrono::{DateTime, Utc};

use betterlite_router::catalog_updates::catalog::CatalogHandle;

use crate::model_block::reload::WriteReload;
use crate::model_reload::live_ids::live_model_ids_snapshot;
// ast-grep-ignore: no-long-names
use crate::model_reload::verdict::raise_if_reload_degraded_serving as raise_if_degraded;
use crate::model_reload::verdict::{ReloadState, WrittenModel};
use crate::model_team_assignment::json::text_field;
use crate::model_team_assignment::team_update::update_team_model_in_db;
use crate::model_team_assignment::types::{StoredDeployment, TeamUpdateContext, UpdateDeployment};
use crate::model_write_fields::access::ModelWriteAccess;
use crate::model_write_fields::error::MemberCallError;
use crate::model_write_fields::fields::{ModelPatch, can_attach_credential, can_set_session_tags};
use crate::model_write_fields::member::{MemberRouterWrite, MemberWrite, ModelWriteGrant};

use super::audit::values;
use super::error::{
    MISSING_ROW, PatchFailure, blocked_admin_only, config_model, db_not_connected, from_field,
    from_team_assignment, from_write, member_refused, storage_disabled, unexpected, unknown_model,
};
use super::ports::{PatchAudit, PatchAuditEntry, RenameRequest, RenameSync, storage_enabled};
use super::request::PatchRequest;
use super::service::Dependencies;
use super::store::{PatchStore, StampedTable, StoredRow};

// The database client and the resolved storage flag, before any read.
pub(super) fn check_gates<H>(dependencies: &Dependencies<'_, H>) -> Result<(), PatchFailure>
where
    H: MemberRouterWrite<Patch = UpdateDeployment, Stored = StoredDeployment>,
{
    if !dependencies.store.connected() {
        return Err(db_not_connected());
    }
    if !storage_enabled(
        dependencies.store_model_in_db,
        dependencies.general_settings,
    ) {
        return Err(storage_disabled());
    }
    Ok(())
}

// get_db_model plus the two refusals for a model no row holds: a configured deployment, then not_found_error.
pub(super) async fn locate(
    model_id: &str,
    store: &dyn PatchStore,
    config_model_ids: &[String],
) -> Result<StoredRow, PatchFailure> {
    let found = store
        .read(model_id)
        .await
        .map_err(|error| from_team_assignment(error, model_id))?;
    let Some(row) = found else {
        return Err(absent_model(model_id, config_model_ids));
    };
    Ok(row)
}

// A model no row holds: a configured deployment gets the config-only refusal, anything else the 404.
fn absent_model(model_id: &str, config_model_ids: &[String]) -> PatchFailure {
    if config_model_ids.iter().any(|model| model == model_id) {
        return config_model();
    }
    unknown_model(model_id)
}

// Deployment's LiteLLM_Params for the stored row, the shape B832 reads the existing credential from.
pub(super) fn stored_write_fields(params: &JsonObject) -> Result<ModelPatch, PatchFailure> {
    let encoded =
        serde_json::to_string(&Json::Object(params.clone())).map_err(|error| unexpected(&error))?;
    serde_json::from_str(&encoded).map_err(|error| unexpected(&error))
}

// can_user_make_model_call for member_operation=update against the stored deployment and the incoming patch.
pub(super) async fn authorize<H>(
    existing: &StoredRow,
    request: &PatchRequest,
    caller: &TeamCaller,
    model_write: &ModelWriteAccess<'_>,
    member_router: Option<&H>,
) -> Result<ModelWriteGrant<H::Grant>, PatchFailure>
where
    H: MemberRouterWrite<Patch = UpdateDeployment, Stored = StoredDeployment>,
{
    let team_id = text_field(&existing.deployment.model_info, "team_id").map(str::to_owned);
    let write = MemberWrite::Update {
        patch: &request.patch,
        existing: &existing.deployment,
    };
    model_write
        .can_make_member_write(caller, team_id.as_deref(), member_router, write)
        .await
        .map_err(member_failure)
}

fn member_failure<Refusal>(error: MemberCallError<Refusal>) -> PatchFailure
where
    Refusal: Display,
{
    match error {
        MemberCallError::Access(access) => from_write(&access),
        MemberCallError::Refused(refusal) => member_refused(&refusal),
    }
}

// A non-null blocked, false included, belongs to a proxy admin alone.
pub(super) fn check_blocked(
    patch: &UpdateDeployment,
    caller: &TeamCaller,
) -> Result<(), PatchFailure> {
    if patch.blocked.is_some() && caller.user_role != Some(UserRole::ProxyAdmin) {
        return Err(blocked_admin_only());
    }
    Ok(())
}

// can_user_attach_credential, the credential-name lookup, can_user_set_aws_session_tags and the strategy guard.
pub(super) async fn check_fields<H>(
    request: &PatchRequest,
    stored: &ModelPatch,
    existing_params: &JsonObject,
    caller: &TeamCaller,
    dependencies: &Dependencies<'_, H>,
) -> Result<(), PatchFailure>
where
    H: MemberRouterWrite<Patch = UpdateDeployment, Stored = StoredDeployment>,
{
    can_attach_credential(
        request.fields.as_ref(),
        Some(stored),
        caller,
        true,
        dependencies.sources.cipher,
    )
    .map_err(|error| from_write(&error))?;
    let incoming = request.patch.litellm_params.as_ref();
    let existing = Some(existing_params);
    dependencies
        .policy
        .check_credential_name(incoming, existing)
        .await
        .map_err(|error| from_field(&error))?;
    can_set_session_tags(request.fields.as_ref(), Some(stored), caller)
        .map_err(|error| from_write(&error))?;
    dependencies
        .policy
        .check_strategy(incoming, existing)
        .map_err(|error| from_field(&error))
}

// _update_team_model_in_db over this pod's stamped row table: updated_by is the caller or the admin name, updated_at the clock at millisecond precision.
pub(super) async fn write<H>(
    prepared: (&UpdateDeployment, &StoredRow),
    grant: &ModelWriteGrant<H::Grant>,
    caller: &TeamCaller,
    dependencies: &Dependencies<'_, H>,
) -> Result<StoredRow, PatchFailure>
where
    H: MemberRouterWrite<Patch = UpdateDeployment, Stored = StoredDeployment>,
    H::Grant: SlotGrant,
{
    let (effective, existing) = prepared;
    let member = match grant {
        ModelWriteGrant::Authorized => None,
        ModelWriteGrant::MemberRouter(approved) => approved.slot(),
    };
    let slot = SlotPatchStore {
        plain: dependencies.store,
        member,
        failure: Mutex::new(None),
    };
    let (updated_by, updated_at) = write_stamp(caller, dependencies.now);
    let writer = StampedTable::new(&slot, updated_by, updated_at);
    let context = TeamUpdateContext {
        writer: &writer,
        model_write: dependencies.model_write,
    };
    let result = update_team_model_in_db(
        &existing.deployment,
        effective,
        &dependencies.sources,
        &dependencies.teams,
        &context,
    )
    .await;
    slot.finish(
        result.map_err(|error| from_team_assignment(error, &existing.deployment.model_id)),
    )?;
    writer.into_row().ok_or_else(|| unexpected(&MISSING_ROW))
}

// write_row's two stamped columns: the caller or the proxy admin name, and the clock at the millisecond column's precision.
fn write_stamp(caller: &TeamCaller, now: DateTime<Utc>) -> (String, String) {
    let updated_by = caller
        .user_id
        .as_deref()
        .filter(|user_id| !user_id.is_empty())
        .unwrap_or(LITELLM_PROXY_ADMIN_NAME)
        .to_owned();
    let updated_at = now.naive_utc().format("%Y-%m-%dT%H:%M:%S%.3f").to_string();
    (updated_by, updated_at)
}

// The rename pair runs only when the stored name equals the requested one and differs from the old one; a rewritten team name never equals the request.
pub(super) async fn sync_rename(
    requested: Option<&str>,
    existing: &StoredRow,
    written: &StoredRow,
    rename: &dyn RenameSync,
) -> Result<(), PatchFailure> {
    let new_name = written.deployment.model_name.as_str();
    if requested != Some(new_name) || new_name == existing.deployment.model_name.as_str() {
        return Ok(());
    }
    rename
        .renamed(&RenameRequest {
            model_id: &written.deployment.model_id,
            old_name: &existing.deployment.model_name,
            new_name,
        })
        .await
        .map_err(|error| unexpected(&error))
}

// live_model_ids_snapshot, clear_cache, the audit event, then raise_if_reload_degraded_serving.
pub(super) struct ReloadCheck<'check> {
    pub existing: &'check StoredRow,
    pub written: &'check StoredRow,
    pub caller: &'check TeamCaller,
    pub audit: &'check dyn PatchAudit,
    pub catalog: Option<&'check CatalogHandle>,
    pub environment: Option<&'check str>,
}

pub(super) async fn judge_reload(
    check: &ReloadCheck<'_>,
    reload: &mut dyn WriteReload,
) -> Result<(), PatchFailure> {
    let live_before = live_model_ids_snapshot(check.catalog);
    let outcome = reload.reload_after_write().await;
    let (before_value, after_value) = values(check.existing, check.written)?;
    check.audit.schedule(PatchAuditEntry {
        model_id: check.written.deployment.model_id.clone(),
        before_value,
        after_value,
        litellm_changed_by: check.caller.user_id.clone(),
    });
    let models = [WrittenModel {
        id: check.written.deployment.model_id.clone(),
        model_info: check
            .written
            .dump
            .get("model_info")
            .cloned()
            .unwrap_or(Json::Null),
    }];
    let state = ReloadState {
        before: &live_before,
        written: &models,
        still_desired: outcome.still_desired.as_ref(),
        live_after: outcome.live_after.as_ref(),
        catalog: check.catalog,
        environment: check.environment,
    };
    raise_if_degraded(&state, "update").map_err(PatchFailure::Proxy)
}
