use crate::model_capability_slot::SlotGrant;
use crate::model_write_fields::member::ModelWriteGrant;
use betterlite_router::catalog_updates::catalog::CatalogHandle;
use betterlite_server_base::team_access::caller::TeamCaller;
use chrono::{DateTime, Utc};

use crate::model_block::reload::WriteReload;
use crate::model_team_assignment::types::{
    PatchSources, StoredDeployment, TeamAssignment, UpdateDeployment,
};
use crate::model_write_fields::access::ModelWriteAccess;
use crate::model_write_fields::member::MemberRouterWrite;
use crate::team_models::store::TeamModelStore;

use super::effective::effective_patch;
use super::error::PatchFailure;
use super::phases;
use super::ports::{MemberGrant, PatchAudit, PatchPolicy, RenameSync, StoredGeneralSettings};
use super::request::PatchRequest;
use super::store::{PatchStore, StoredRow};

// Everything patch_model reads besides the request and caller: the store, the flag, B836's writer, B832's policy, the rename and audit effects, and the reload inputs.
pub struct Dependencies<
    'deps,
    H: MemberRouterWrite<Patch = UpdateDeployment, Stored = StoredDeployment>,
> {
    pub store: &'deps dyn PatchStore,
    pub store_model_in_db: bool,
    pub general_settings: Option<&'deps StoredGeneralSettings>,
    pub config_model_ids: &'deps [String],
    pub teams: TeamAssignment<'deps, dyn TeamModelStore + 'deps>,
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
    H: MemberRouterWrite<Patch = UpdateDeployment, Stored = StoredDeployment>,
    H::Grant: SlotGrant,
{
    let checked = dependencies.prepare_patch(model_id, request, caller).await;
    let outcome = match checked {
        Ok(prepared) => {
            dependencies
                .commit_patch(&prepared, request, caller, reload)
                .await
        }
        Err(failure) => Err(failure),
    };
    if let Err(failure) = &outcome {
        tracing::error!("Error in patch_model: {failure:?}");
    }
    outcome
}

// LiteLLM's order: gates, the row, authorization, the effective patch, blocked, the field checks, the write, the rename pair, then the reload verdict.
impl<H> Dependencies<'_, H>
where
    H: MemberRouterWrite<Patch = UpdateDeployment, Stored = StoredDeployment>,
    H::Grant: SlotGrant,
{
    // Every check up to the effective patch; nothing is written yet.
    async fn prepare_patch(
        &self,
        model_id: &str,
        request: &PatchRequest,
        caller: &TeamCaller,
    ) -> Result<Prepared<H::Grant>, PatchFailure> {
        phases::check_gates(self)?;
        let existing = phases::locate(model_id, self.store, self.config_model_ids).await?;
        let stored_fields = phases::stored_write_fields(&existing.deployment.litellm_params)?;
        let member = phases::authorize(
            &existing,
            request,
            caller,
            self.model_write,
            self.member_router,
        )
        .await?;
        let kind = if matches!(&member, ModelWriteGrant::MemberRouter(_)) {
            MemberGrant::MemberAutoRouter
        } else {
            MemberGrant::Standard
        };
        let effective = effective_patch(&request.patch, &existing.deployment, kind, self.policy);
        phases::check_blocked(&request.patch, caller)?;
        phases::check_fields(
            request,
            &stored_fields,
            &existing.deployment.litellm_params,
            caller,
            self,
        )
        .await?;
        Ok(Prepared {
            member,
            existing,
            effective,
        })
    }

    // The write, the conditional rename pair, then the reload verdict.
    async fn commit_patch(
        &self,
        prepared: &Prepared<H::Grant>,
        request: &PatchRequest,
        caller: &TeamCaller,
        reload: &mut dyn WriteReload,
    ) -> Result<StoredRow, PatchFailure> {
        let written = phases::write(
            (&prepared.effective, &prepared.existing),
            &prepared.member,
            caller,
            self,
        )
        .await?;
        phases::sync_rename(
            request.patch.model_name.as_deref(),
            &prepared.existing,
            &written,
            self.rename,
        )
        .await?;
        phases::judge_reload(
            &phases::ReloadCheck {
                existing: &prepared.existing,
                written: &written,
                caller,
                audit: self.audit,
                catalog: self.catalog,
                environment: self.environment,
            },
            reload,
        )
        .await?;
        Ok(written)
    }
}

// prepare_patch's answer: the stored row and the effective patch the checks approved.
struct Prepared<Grant> {
    member: ModelWriteGrant<Grant>,
    existing: StoredRow,
    effective: UpdateDeployment,
}
