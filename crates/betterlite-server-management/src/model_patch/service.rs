use std::fmt::Display;

use betterlite_auth::user_roles::UserRole;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::catalog::CatalogHandle;
use betterlite_server_base::team_access::caller::TeamCaller;
use chrono::{DateTime, Utc};

use crate::model_block::reload::WriteReload;
use crate::model_reload::live_ids::live_model_ids_snapshot;
// ast-grep-ignore: no-long-names
use crate::model_reload::verdict::raise_if_reload_degraded_serving as raise_if_degraded;
use crate::model_reload::verdict::{ReloadState, WrittenModel};
use crate::model_team_assignment::json::text_field;
use crate::model_team_assignment::team_update::update_team_model_in_db;
use crate::model_team_assignment::types::{
    PatchSources, StoredDeployment, TeamAssignment, TeamUpdateContext, UpdateDeployment,
};
use crate::model_write_fields::access::ModelWriteAccess;
use crate::model_write_fields::error::MemberCallError;
use crate::model_write_fields::fields::{ModelPatch, can_attach_credential, can_set_session_tags};
use crate::model_write_fields::member::{MemberRouterWrite, MemberWrite, ModelWriteGrant};
use crate::team_models::store::TeamModelStore;

use super::audit::values;
use super::effective::effective_patch;
use super::error::{
    MISSING_ROW, PatchFailure, blocked_admin_only, config_model, db_not_connected, from_field,
    from_team_assignment, from_write, member_refused, storage_disabled, unexpected, unknown_model,
};
use super::ports::{
    MemberGrant, PatchAudit, PatchAuditEntry, PatchPolicy, RenameRequest, RenameSync,
};
use super::request::PatchRequest;
use super::store::{PatchStore, StampedTable, StoredRow};

// Everything patch_model reads besides the request and caller: the row store, the storage flag, the config deployments,
// B836's write service, B832's policy hook, the rename and audit effects, and the reload verdict's inputs.
pub struct Dependencies<
    'deps,
    H: MemberRouterWrite<Patch = UpdateDeployment, Stored = StoredDeployment> + ?Sized,
> {
    pub store: &'deps dyn PatchStore,
    pub store_model_in_db: bool,
    pub config_model_ids: &'deps [String],
    pub teams: TeamAssignment<'deps, dyn TeamModelStore>,
    pub model_write: &'deps ModelWriteAccess<'deps>,
    pub sources: PatchSources<'deps>,
    pub policy: &'deps dyn PatchPolicy,
    pub member_router: Option<&'deps H>,
    pub rename: &'deps dyn RenameSync,
    pub audit: &'deps dyn PatchAudit,
    pub catalog: Option<&'deps CatalogHandle>,
    pub environment: Option<&'deps str>,
    pub now: DateTime<Utc>,
}

// PATCH /model/{model_id}/update: patch_model's body, with its outer catch-all log.
pub async fn patch_stored_model<H>(
    model_id: &str,
    request: &PatchRequest,
    caller: &TeamCaller,
    dependencies: &Dependencies<'_, H>,
    reload: &mut dyn WriteReload,
) -> Result<StoredRow, PatchFailure>
where
    H: MemberRouterWrite<Patch = UpdateDeployment, Stored = StoredDeployment> + ?Sized,
{
    let outcome = run_patch(model_id, request, caller, dependencies, reload).await;
    if let Err(failure) = &outcome {
        tracing::error!("Error in patch_model: {failure:?}");
    }
    outcome
}

// LiteLLM's order: gates, the stored deployment, authorization, the effective patch, blocked, the field checks, the
// write, the rename pair, then the reload verdict after the audit event is queued.
async fn run_patch<H>(
    model_id: &str,
    request: &PatchRequest,
    caller: &TeamCaller,
    dependencies: &Dependencies<'_, H>,
    reload: &mut dyn WriteReload,
) -> Result<StoredRow, PatchFailure>
where
    H: MemberRouterWrite<Patch = UpdateDeployment, Stored = StoredDeployment> + ?Sized,
{
    check_gates(dependencies)?;
    let existing = locate(model_id, dependencies).await?;
    let stored_fields = stored_write_fields(&existing.deployment.litellm_params)?;
    let grant = authorize(&existing, request, caller, dependencies).await?;
    let member = matches!(grant, ModelWriteGrant::MemberRouter(_));
    let kind = if member {
        MemberGrant::MemberAutoRouter
    } else {
        MemberGrant::Standard
    };
    let effective = effective_patch(
        &request.patch,
        &existing.deployment,
        kind,
        dependencies.policy,
    );
    check_blocked(&request.patch, caller)?;
    check_fields(
        request,
        &stored_fields,
        &existing.deployment.litellm_params,
        caller,
        dependencies,
    )
    .await?;
    let written = write(&effective, &existing, caller, dependencies).await?;
    sync_rename(
        request.patch.model_name.as_deref(),
        &existing,
        &written,
        dependencies,
    )
    .await?;
    judge_reload(&existing, &written, caller, dependencies, reload).await?;
    Ok(written)
}

// The database client and the storage flag, before any read.
fn check_gates<H>(dependencies: &Dependencies<'_, H>) -> Result<(), PatchFailure>
where
    H: MemberRouterWrite<Patch = UpdateDeployment, Stored = StoredDeployment> + ?Sized,
{
    if !dependencies.store.connected() {
        return Err(db_not_connected());
    }
    if !dependencies.store_model_in_db {
        return Err(storage_disabled());
    }
    Ok(())
}

// get_db_model plus the two refusals for a model no row holds: a configured deployment, then not_found_error.
async fn locate<H>(
    model_id: &str,
    dependencies: &Dependencies<'_, H>,
) -> Result<StoredRow, PatchFailure>
where
    H: MemberRouterWrite<Patch = UpdateDeployment, Stored = StoredDeployment> + ?Sized,
{
    let found = dependencies
        .store
        .read(model_id)
        .await
        .map_err(|error| from_team_assignment(error, model_id))?;
    let Some(row) = found else {
        let configured = dependencies
            .config_model_ids
            .iter()
            .any(|model| model == model_id);
        return Err(if configured {
            config_model()
        } else {
            unknown_model(model_id)
        });
    };
    Ok(row)
}

// Deployment's LiteLLM_Params for the stored row, the shape B832 reads the existing credential from.
fn stored_write_fields(params: &JsonObject) -> Result<ModelPatch, PatchFailure> {
    let encoded =
        serde_json::to_string(&Json::Object(params.clone())).map_err(|error| unexpected(&error))?;
    serde_json::from_str(&encoded).map_err(|error| unexpected(&error))
}

// can_user_make_model_call for member_operation=update against the stored deployment and the incoming patch.
async fn authorize<H>(
    existing: &StoredRow,
    request: &PatchRequest,
    caller: &TeamCaller,
    dependencies: &Dependencies<'_, H>,
) -> Result<ModelWriteGrant<H::Grant>, PatchFailure>
where
    H: MemberRouterWrite<Patch = UpdateDeployment, Stored = StoredDeployment> + ?Sized,
{
    let team_id = text_field(&existing.deployment.model_info, "team_id").map(str::to_owned);
    let write = MemberWrite::Update {
        patch: &request.patch,
        existing: &existing.deployment,
    };
    dependencies
        .model_write
        .can_make_member_write(
            caller,
            team_id.as_deref(),
            dependencies.member_router,
            write,
        )
        .await
        .map_err(member_failure)
}

fn member_failure<Refusal: Display>(error: MemberCallError<Refusal>) -> PatchFailure {
    match error {
        MemberCallError::Access(access) => from_write(access),
        MemberCallError::Refused(refusal) => member_refused(&refusal),
    }
}

// A non-null blocked, false included, belongs to a proxy admin alone.
fn check_blocked(patch: &UpdateDeployment, caller: &TeamCaller) -> Result<(), PatchFailure> {
    if patch.blocked.is_some() && caller.user_role != Some(UserRole::ProxyAdmin) {
        return Err(blocked_admin_only());
    }
    Ok(())
}

// can_user_attach_credential, the credential-name lookup, can_user_set_aws_session_tags and the strategy guard.
async fn check_fields<H>(
    request: &PatchRequest,
    stored: &ModelPatch,
    existing_params: &JsonObject,
    caller: &TeamCaller,
    dependencies: &Dependencies<'_, H>,
) -> Result<(), PatchFailure>
where
    H: MemberRouterWrite<Patch = UpdateDeployment, Stored = StoredDeployment> + ?Sized,
{
    can_attach_credential(
        request.fields.as_ref(),
        Some(stored),
        caller,
        true,
        dependencies.sources.cipher,
    )
    .map_err(from_write)?;
    let incoming = request.patch.litellm_params.as_ref();
    let existing = Some(existing_params);
    dependencies
        .policy
        .check_credential_name(incoming, existing)
        .await
        .map_err(from_field)?;
    can_set_session_tags(request.fields.as_ref(), Some(stored), caller).map_err(from_write)?;
    dependencies
        .policy
        .check_strategy(incoming, existing)
        .map_err(from_field)
}

// _update_team_model_in_db over this pod's stamped row table: updated_by is the caller or the proxy admin name, and
// updated_at is the clock's UTC value written with the millisecond column's precision.
async fn write<H>(
    effective: &UpdateDeployment,
    existing: &StoredRow,
    caller: &TeamCaller,
    dependencies: &Dependencies<'_, H>,
) -> Result<StoredRow, PatchFailure>
where
    H: MemberRouterWrite<Patch = UpdateDeployment, Stored = StoredDeployment> + ?Sized,
{
    let updated_by = caller
        .user_id
        .as_deref()
        .filter(|user_id| !user_id.is_empty())
        .unwrap_or(LITELLM_PROXY_ADMIN_NAME);
    let updated_at = dependencies
        .now
        .naive_utc()
        .format("%Y-%m-%dT%H:%M:%S%.3f")
        .to_string();
    let writer = StampedTable::new(dependencies.store, updated_by.to_owned(), updated_at);
    let context = TeamUpdateContext {
        writer: &writer,
        model_write: dependencies.model_write,
    };
    update_team_model_in_db(
        &existing.deployment,
        effective,
        &dependencies.sources,
        &dependencies.teams,
        &context,
    )
    .await
    .map_err(|error| from_team_assignment(error, &existing.deployment.model_id))?;
    writer.into_row().ok_or_else(|| unexpected(&MISSING_ROW))
}

// The three-part condition before the rename pair: a stored name that equals the requested one and differs from the
// old one. A team-internal rewritten name never equals the requested one.
async fn sync_rename<H>(
    requested: Option<&str>,
    existing: &StoredRow,
    written: &StoredRow,
    dependencies: &Dependencies<'_, H>,
) -> Result<(), PatchFailure>
where
    H: MemberRouterWrite<Patch = UpdateDeployment, Stored = StoredDeployment> + ?Sized,
{
    let new_name = written.deployment.model_name.as_str();
    if requested != Some(new_name) || new_name == existing.deployment.model_name.as_str() {
        return Ok(());
    }
    dependencies
        .rename
        .renamed(&RenameRequest {
            model_id: &written.deployment.model_id,
            old_name: &existing.deployment.model_name,
            new_name,
        })
        .await
        .map_err(|error| unexpected(&error))
}

// live_model_ids_snapshot, clear_cache, the audit event, then raise_if_reload_degraded_serving.
async fn judge_reload<H>(
    existing: &StoredRow,
    written: &StoredRow,
    caller: &TeamCaller,
    dependencies: &Dependencies<'_, H>,
    reload: &mut dyn WriteReload,
) -> Result<(), PatchFailure>
where
    H: MemberRouterWrite<Patch = UpdateDeployment, Stored = StoredDeployment> + ?Sized,
{
    let live_before = live_model_ids_snapshot(dependencies.catalog);
    let outcome = reload.reload_after_write().await;
    let (before_value, after_value) = values(existing, written)?;
    dependencies.audit.schedule(PatchAuditEntry {
        model_id: written.deployment.model_id.clone(),
        before_value,
        after_value,
        litellm_changed_by: caller.user_id.clone(),
    });
    let models = [WrittenModel {
        id: written.deployment.model_id.clone(),
        model_info: written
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
        catalog: dependencies.catalog,
        environment: dependencies.environment,
    };
    raise_if_degraded(&state, "update").map_err(PatchFailure::Proxy)
}
