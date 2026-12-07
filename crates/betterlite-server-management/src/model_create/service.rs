use std::collections::BTreeSet;

use betterlite_models::decisions::Json;
use betterlite_models::request_pricing::fields::without_server_derived_pricing;
use betterlite_router::catalog_updates::catalog::CatalogHandle;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_server_base::team_access::caller::TeamCaller;

use crate::jobs::ptu::attribution::PtuAttribution;
use crate::model_block::reload::WriteReload;
use crate::model_effective_fields::ptu::{check_ptu_fields_allowed, check_ptu_model_info};
use crate::model_ptu_pricing::zeroed::ptu_priced_deployment;
use crate::model_reload::cache::ReconcileOutcome;
use crate::model_reload::live_ids::live_model_ids_snapshot;
use crate::model_reload::verdict::{ReloadState, WrittenModel, raise_if_reload_degraded_serving};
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
use super::error::{CreateFailure, field_refusal, ptu_refusal};
use super::request::CreateModelRequest;
use super::slack::{AddedAlert, ModelAddedAlerts};

// Everything add_new_model reads besides the request and the caller: the table, the authorization
// ports, the two B1213 checks, the PTU flag and the reload verdict's liveness inputs.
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
    S: TeamModelStore + ?Sized,
{
    let Some(writer) = &dependencies.writer else {
        return Err(CreateFailure::database_not_connected());
    };
    let deployment = &request.deployment;
    let team_id = match deployment.model_info.get("team_id") {
        Some(Json::Text(team)) => Some(team.as_str()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    };
    let grant = dependencies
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
            MemberCallError::Refused(refusal) => CreateFailure::escaped(&refusal),
        })?;
    can_attach_credential(Some(&request.fields), None, caller, false, writer.cipher)
        .map_err(|error| CreateFailure::rejection(&error))?;
    can_set_session_tags(Some(&request.fields), None, caller)
        .map_err(|error| CreateFailure::rejection(&error))?;
    dependencies
        .checks
        .check(&deployment.litellm_params)
        .map_err(CreateFailure::refusal)?;
    let mut model_info = without_server_derived_pricing(&deployment.model_info);
    if matches!(grant, ModelWriteGrant::MemberRouter(_)) {
        model_info.insert("member_auto_router".to_owned(), Json::Bool(true));
    }
    check_ptu_fields_allowed(&model_info, dependencies.attribution)
        .await
        .and_then(|()| check_ptu_model_info(&model_info))
        .map_err(|error| CreateFailure::refusal(field_refusal(&error)))?;
    let mut params = deployment.litellm_params.clone();
    ptu_priced_deployment(&mut params, &mut model_info, dependencies.attribution)
        .await
        .map_err(|error| CreateFailure::refusal(ptu_refusal(&error)))?;
    let priced = DeploymentSpec {
        model_name: deployment.model_name.clone(),
        litellm_params: params,
        model_info,
        extra: deployment.extra.clone(),
    };
    if !dependencies.store_model_in_db {
        return Err(CreateFailure::storage_disabled());
    }
    let live_before = live_model_ids_snapshot(dependencies.catalog);
    let mut row = match write_row(&priced, writer, &dependencies.teams).await {
        Ok(row) => row,
        Err(error) => return Err(write_failure(error)),
    };
    // the table mirrors litellm_params prices onto model_info when it reads a row back;
    // add_new_model answers with the model_info it stored, so the response drops what the read added
    for field in MIRRORED_PRICING_FIELDS {
        if !priced.model_info.contains_key(field) {
            row.model_info.shift_remove(field);
        }
    }
    let outcome = reload.reload_after_write().await;
    if is_slack_target(dependencies.alerting) {
        let alert = AddedAlert {
            model_name: &row.model_name,
            litellm_model_name: &priced.model_name,
            model_info: &row.model_info,
        };
        // a failed Slack alert is logged and never blocks the /model/new response
        if let Err(error) = dependencies.alerts.model_added_alert(&alert).await {
            tracing::warn!("the model was added, but the Slack alert failed: {error}");
        }
    }
    judge_reload(
        &row,
        &live_before,
        &outcome,
        dependencies.catalog,
        dependencies.environment,
    )?;
    Ok(row)
}

// the add_new_model try body: the plain table, or the team write that renames the row and grants the public name
async fn write_row<S>(
    priced: &DeploymentSpec,
    writer: &ModelWriter<'_>,
    teams: &TeamAssignment<'_, S>,
) -> Result<StoredDeployment, ModelTeamAssignmentError>
where
    S: TeamModelStore + ?Sized,
{
    let record = priced.to_json();
    match priced.model_info.get("team_id") {
        Some(Json::Text(_)) => match add_team_model_to_db(&record, writer, teams).await? {
            Some(row) => Ok(row),
            None => Err(ModelTeamAssignmentError::Failure {
                message: "the team deployment has no team_id".to_owned(),
            }),
        },
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => add_model_to_db(&record, writer).await,
    }
}

// add_new_model's inner catch: the team grant's HTTPExceptions reach the outer catch, every other
// write failure is logged and answered by the None response's 500.
fn write_failure(error: ModelTeamAssignmentError) -> CreateFailure {
    if let ModelTeamAssignmentError::TeamModels(team_error) = &error
        && let Some(detail) = team_error.detail()
    {
        return CreateFailure::http(i64::from(team_error.status_code().as_u16()), detail);
    }
    tracing::error!("Exception in add_new_model: {error}");
    CreateFailure::write_failed()
}

fn is_slack_target(alerting: &[String]) -> bool {
    alerting.iter().any(|target| target == "slack")
}

// raise_if_reload_degraded_serving: the row is durable, and the 500 speaks only for this pod's serving state.
fn judge_reload(
    row: &StoredDeployment,
    live_before: &BTreeSet<String>,
    outcome: &ReconcileOutcome,
    catalog: Option<&CatalogHandle>,
    environment: Option<&str>,
) -> Result<(), CreateFailure> {
    let written = [WrittenModel {
        id: row.model_id.clone(),
        model_info: Json::Object(row.model_info.clone()),
    }];
    let state = ReloadState {
        before: live_before,
        written: &written,
        still_desired: outcome.still_desired.as_ref(),
        live_after: outcome.live_after.as_ref(),
        catalog,
        environment,
    };
    raise_if_reload_degraded_serving(&state, "create").map_err(CreateFailure::degraded)
}
