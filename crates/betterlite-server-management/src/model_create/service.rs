use crate::model_capability_slot::{AutoRouterCapabilitySlot, SlotGrant};
use betterlite_db::stored_cipher::DbCipher;
use betterlite_models::decisions::Json;
use betterlite_models::request_pricing::fields::without_server_derived_pricing;
use betterlite_router::catalog_updates::catalog::CatalogHandle;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_server_base::team_access::caller::TeamCaller;
use std::sync::{Mutex, PoisonError};

use crate::jobs::ptu::attribution::PtuAttribution;
use crate::model_block::reload::WriteReload;
use crate::model_effective_fields::ptu::{check_ptu_fields_allowed, check_ptu_model_info};
use crate::model_ptu_pricing::zeroed::ptu_priced_deployment;
use crate::model_reload::live_ids::live_model_ids_snapshot;
// ast-grep-ignore: no-long-names
use crate::model_reload::verdict::raise_if_reload_degraded_serving as raise_if_degraded;
use crate::model_reload::verdict::{ReloadState, WrittenModel};
use crate::model_team_assignment::add::{add_model_to_db, add_team_model_to_db};
use crate::model_team_assignment::error::ModelTeamAssignmentError;
use crate::model_team_assignment::types::{
    MIRRORED_PRICING_FIELDS, ModelWriter, StoredDeployment, TeamAssignment,
};
use crate::model_write_fields::access::ModelWriteAccess;
use crate::model_write_fields::error::MemberCallError;
use crate::model_write_fields::fields::{ModelPatch, can_attach_credential, can_set_session_tags};
use crate::model_write_fields::member::{MemberRouterWrite, MemberWrite, ModelWriteGrant};
use crate::team_models::store::TeamModelStore;

use super::checks::ModelWriteChecks;
use super::error::{
    CreateFailure, DB_NOT_CONNECTED, STORAGE_DISABLED, WRITE_FAILED, field_refusal, ptu_refusal,
};
use super::request::CreateModelRequest;
use super::slack::{AddedAlert, ModelAddedAlerts};

// Everything add_new_model reads besides the request and the caller: the table, auth ports, the two B1213 checks, the PTU flag and the reload verdict's inputs.
pub struct Dependencies<
    'deps,
    H: MemberRouterWrite + ?Sized,
    S: TeamModelStore + ?Sized = dyn TeamModelStore,
> {
    pub writer: Option<ModelWriter<'deps>>,
    pub store_model_in_db: bool,
    pub access: &'deps ModelWriteAccess<'deps>,
    pub member_router: Option<&'deps H>,
    pub teams: TeamAssignment<'deps, S>,
    pub checks: &'deps dyn ModelWriteChecks,
    pub attribution: &'deps dyn PtuAttribution,
    pub catalog: Option<&'deps CatalogHandle>,
    pub environment: Option<&'deps str>,
    pub alerting: &'deps [String],
    pub alerts: &'deps dyn ModelAddedAlerts,
}

pub async fn create_stored_model<H, S>(
    request: &CreateModelRequest,
    caller: &TeamCaller,
    dependencies: &Dependencies<'_, H, S>,
    reload: &mut dyn WriteReload,
) -> Result<StoredDeployment, CreateFailure>
where
    H: MemberRouterWrite<Stored = DeploymentSpec, Patch = ModelPatch>,
    H::Grant: SlotGrant,
    S: TeamModelStore + ?Sized,
{
    let Some(writer) = &dependencies.writer else {
        return Err(CreateFailure::http(500, DB_NOT_CONNECTED.to_owned()));
    };
    let grant = authorize(request, caller, dependencies).await?;
    check_fields(request, caller, dependencies.checks, writer.cipher)?;
    let member_auto_router = matches!(grant, ModelWriteGrant::MemberRouter(_));
    let priced = priced_deployment(request, member_auto_router, dependencies.attribution).await?;
    if !dependencies.store_model_in_db {
        return Err(CreateFailure::http(500, STORAGE_DISABLED.to_owned()));
    }
    let live_before = live_model_ids_snapshot(dependencies.catalog);
    let row = persist_slotted(&priced, writer, &dependencies.teams, &grant).await?;
    let outcome = reload.reload_after_write().await;
    notify(dependencies.alerting, dependencies.alerts, &row, &priced).await;
    // the row is durable, and the 500 speaks only for this pod's serving state
    let written = [WrittenModel {
        id: row.model_id.clone(),
        model_info: Json::Object(row.model_info.clone()),
    }];
    let state = ReloadState {
        before: &live_before,
        written: &written,
        still_desired: outcome.still_desired.as_ref(),
        live_after: outcome.live_after.as_ref(),
        catalog: dependencies.catalog,
        environment: dependencies.environment,
    };
    raise_if_degraded(&state, "create").map_err(|exception| CreateFailure { exception })?;
    Ok(row)
}

// can_user_make_model_call: the create grant is decided before any write field is judged.
async fn authorize<H, S>(
    request: &CreateModelRequest,
    caller: &TeamCaller,
    dependencies: &Dependencies<'_, H, S>,
) -> Result<ModelWriteGrant<H::Grant>, CreateFailure>
where
    H: MemberRouterWrite<Stored = DeploymentSpec, Patch = ModelPatch>,
    S: TeamModelStore + ?Sized,
{
    let deployment = &request.deployment;
    let team_id = match deployment.model_info.get("team_id") {
        Some(Json::Text(team)) => Some(team.as_str()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    };
    dependencies
        .access
        .can_make_member_write::<H>(
            caller,
            team_id,
            dependencies.member_router,
            MemberWrite::Create { deployment },
        )
        .await
        .map_err(|error| match error {
            MemberCallError::Access(access) => CreateFailure::rejection(&access),
            MemberCallError::Refused(refusal) => {
                CreateFailure::http(400, format!("Authentication Error, {refusal}"))
            }
        })
}

// can_user_attach_credential, can_user_set_aws_session_tags and the strategy and rate-limit checks, in LiteLLM's order.
fn check_fields(
    request: &CreateModelRequest,
    caller: &TeamCaller,
    checks: &dyn ModelWriteChecks,
    cipher: &DbCipher,
) -> Result<(), CreateFailure> {
    can_attach_credential(Some(&request.fields), None, caller, false, cipher)
        .map_err(|error| CreateFailure::rejection(&error))?;
    can_set_session_tags(Some(&request.fields), None, caller)
        .map_err(|error| CreateFailure::rejection(&error))?;
    checks
        .check(&request.deployment.litellm_params)
        .map_err(CreateFailure::refusal)
}

// The server-derived pricing strip, the member marker, the PTU refusals and _ptu_priced_deployment.
async fn priced_deployment(
    request: &CreateModelRequest,
    member_auto_router: bool,
    attribution: &dyn PtuAttribution,
) -> Result<DeploymentSpec, CreateFailure> {
    let deployment = &request.deployment;
    let mut model_info = without_server_derived_pricing(&deployment.model_info);
    if member_auto_router {
        model_info.insert("member_auto_router".to_owned(), Json::Bool(true));
    }
    check_ptu_fields_allowed(&model_info, attribution)
        .await
        .and_then(|()| check_ptu_model_info(&model_info))
        .map_err(|error| CreateFailure::refusal(field_refusal(&error)))?;
    let mut params = deployment.litellm_params.clone();
    ptu_priced_deployment(&mut params, &mut model_info, attribution)
        .await
        .map_err(|error| CreateFailure::refusal(ptu_refusal(&error)))?;
    Ok(DeploymentSpec {
        model_name: deployment.model_name.clone(),
        litellm_params: params,
        model_info,
        extra: deployment.extra.clone(),
    })
}

// The row write: the plain insert, or the team write that renames the row and grants the public name, then the inner catch and the mirrored price keys the table adds on read.
async fn persist<S>(
    priced: &DeploymentSpec,
    writer: &ModelWriter<'_>,
    teams: &TeamAssignment<'_, S>,
) -> Result<Option<StoredDeployment>, ModelTeamAssignmentError>
where
    S: TeamModelStore + ?Sized,
{
    let record = priced.to_json();
    match priced.model_info.get("team_id") {
        Some(Json::Text(_)) => add_team_model_to_db(&record, writer, teams).await,
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => add_model_to_db(&record, writer).await.map(Some),
    }
}

fn normalize_row(
    priced: &DeploymentSpec,
    written: Result<Option<StoredDeployment>, ModelTeamAssignmentError>,
) -> Result<StoredDeployment, CreateFailure> {
    let mut row = written
        .and_then(|row| {
            row.ok_or_else(|| ModelTeamAssignmentError::Failure {
                message: "the team deployment has no team_id".to_owned(),
            })
        })
        .map_err(|error| write_failure(&error))?;
    for field in MIRRORED_PRICING_FIELDS {
        if !priced.model_info.contains_key(field) {
            row.model_info.shift_remove(field);
        }
    }
    Ok(row)
}

// The Slack alert after the write: a failed alert is logged and never blocks the /model/new response.
async fn notify(
    alerting: &[String],
    alerts: &dyn ModelAddedAlerts,
    row: &StoredDeployment,
    priced: &DeploymentSpec,
) {
    if !alerting.iter().any(|target| target == "slack") {
        return;
    }
    let alert = AddedAlert {
        model_name: &row.model_name,
        litellm_model_name: &priced.model_name,
        model_info: &row.model_info,
    };
    if let Err(error) = alerts.model_added_alert(&alert).await {
        tracing::warn!("the model was added, but the Slack alert failed: {error}");
    }
}

// add_new_model's inner catch: the team grant's HTTPExceptions reach the outer catch, every other write failure is logged and answered by the None response's 500.
fn write_failure(error: &ModelTeamAssignmentError) -> CreateFailure {
    if let ModelTeamAssignmentError::TeamModels(team_error) = error
        && let Some(detail) = team_error.detail()
    {
        return CreateFailure::http(i64::from(team_error.status_code().as_u16()), detail);
    }
    tracing::error!("Exception in add_new_model: {error}");
    CreateFailure::http(500, WRITE_FAILED.to_owned())
}

async fn persist_slotted<G, S>(
    priced: &DeploymentSpec,
    writer: &ModelWriter<'_>,
    teams: &TeamAssignment<'_, S>,
    grant: &ModelWriteGrant<G>,
) -> Result<StoredDeployment, CreateFailure>
where
    G: SlotGrant,
    S: TeamModelStore + ?Sized,
{
    let member = match grant {
        ModelWriteGrant::Authorized => None,
        ModelWriteGrant::MemberRouter(approved) => approved.slot(),
    };
    let slot = AutoRouterCapabilitySlot {
        plain: writer.slot.unwrap_or(writer.table),
        member,
        failure: Mutex::new(None),
        effective_params: &priced.litellm_params,
        model_id: None,
    };
    let scoped_writer = ModelWriter {
        table: writer.table,
        slot: Some(&slot),
        cipher: writer.cipher,
        new_master_key: writer.new_master_key,
        actor: writer.actor,
    };
    let result = persist(priced, &scoped_writer, teams).await;
    slot.failure
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner)
        .map_or_else(
            || normalize_row(priced, result),
            |error| {
                Err(CreateFailure::http(
                    i64::from(error.status()),
                    error.to_string(),
                ))
            },
        )
}
