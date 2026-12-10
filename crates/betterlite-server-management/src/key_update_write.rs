mod columns;
pub mod effects;
pub mod error;
pub mod fixtures;
pub mod server;
pub mod teams;
mod tests;
mod validation;
mod write;

use betterlite_config::sections::key_limit_policy::UpperboundKeyGenerateParams;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_server_base::key_fields::policy::{PolicyOperation, PolicyRequestBody};
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use secrecy::ExposeSecret as _;

use self::effects::UpdateEffects;
use self::error::UpdateError;
use self::teams::TeamChecks;
use crate::key_limit_policy::request::KeyLimitRequest;
use crate::key_limit_policy::upperbound::{TimeContext, enforce_upperbound};
use crate::key_patch_fields::Row;
use crate::key_patch_policy::deps::PatchDeps;
use crate::key_patch_policy::object_permission::with_validated_object_permission as validate_permission; // ast-grep-ignore: no-long-names - shared B774 entry point
use crate::key_policy_fields::columns::update_policy_request;
use crate::key_policy_fields::hooks::{
    HookPolicyError, KeyHooks, POLICY_NOT_COROUTINE, enforce_key_policy_hook,
    enforce_key_update_hook,
};
use crate::key_reassignment::existing_key::get_and_validate_existing_key;

pub struct UpdateContext<'context> {
    pub deps: &'context PatchDeps<'context>,
    pub teams: &'context dyn TeamChecks,
    pub hooks: &'context KeyHooks,
    pub upperbound: Option<&'context UpperboundKeyGenerateParams>,
    pub time: TimeContext<'context>,
    pub existing: Option<LiteLLMVerificationToken>,
    pub effects: &'context dyn UpdateEffects,
    pub changed_by: Option<&'context str>,
}

pub async fn process(
    data: &UpdateKeyRequest,
    context: UpdateContext<'_>,
) -> Result<Row, UpdateError> {
    validation::initial(data, context.deps)?;
    let existing = match context.existing.as_ref() {
        Some(prefetched) => prefetched.clone(),
        None => {
            let key = data.base.key_fields.key.as_ref().and_then(Option::as_ref);
            get_and_validate_existing_key(
                key.map(|value| value.expose_secret()),
                None,
                context.deps.client,
            )
            .await
            .map_err(UpdateError::from)?
        }
    };
    validation::existing(data, &existing, &context).await?;
    enforce_key_update_hook(context.hooks.update.as_ref(), data).await?;
    let limits = KeyLimitRequest::from(data);
    enforce_upperbound(&limits, context.upperbound, false, &context.time)?;
    let team = validation::team(data, &existing, &context).await?;
    let request = validate_permission(data, team.as_ref(), &existing, context.deps)
        .await
        .map_err(UpdateError::Validation)?;
    let patch = context.effects.prepare(&request, &existing).await?;
    policy(&context, &request, &existing, &patch).await?;
    write::execute(&context, request, existing, patch).await
}

async fn policy(
    context: &UpdateContext<'_>,
    request: &UpdateKeyRequest,
    existing: &LiteLLMVerificationToken,
    patch: &Row,
) -> Result<(), UpdateError> {
    if let Some(hook) = context.hooks.policy.as_ref() {
        let handle = hook
            .object
            .loaded
            .handle(&hook.host)
            .map_err(|source| HookPolicyError::Call(Box::new(source)))?;
        if !handle.is_async {
            return Err(UpdateError::Hook(HookPolicyError::NotCoroutine {
                message: POLICY_NOT_COROUTINE,
            }));
        }
        let policy_request = update_policy_request(
            PolicyOperation::Update,
            existing,
            patch,
            PolicyRequestBody::Update(request.clone()),
        )?;
        enforce_key_policy_hook(Some(hook), || Ok(policy_request)).await?;
    }
    Ok(())
}
