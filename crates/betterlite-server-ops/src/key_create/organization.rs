use betterlite_server_base::key_fields::request::GenerateKeyRequest;
use betterlite_server_management::key_limit_policy::request::KeyLimitRequest;

use super::error::KeyCreateError;
use super::service::CreateRun;

// the org block runs after the key-format checks, and only with a database
pub(super) async fn guard_organization(
    run: &CreateRun<'_>,
    data: &GenerateKeyRequest,
) -> Result<(), KeyCreateError> {
    let Some(organization_id) = data.generate.organization_id.clone().flatten() else {
        return Ok(());
    };
    if !run.effects.has_database() {
        return Ok(());
    }
    let inherited = run
        .team
        .and_then(|team| team.team.fields.base.organization_id.as_deref())
        == Some(organization_id.as_str());
    if !run.caller.is_proxy_admin() && !inherited {
        run.effects
            .validate_org_assignment(run.caller.user_id.as_deref(), &organization_id)
            .await?;
    }
    let Some(organization) = run.effects.load_organization(&organization_id).await? else {
        return Err(KeyCreateError::text(
            400,
            format!("Organization not found for organization_id={organization_id}"),
        ));
    };
    run.effects
        .org_limits(&organization, &KeyLimitRequest::from(data))
        .await?;
    Ok(())
}
