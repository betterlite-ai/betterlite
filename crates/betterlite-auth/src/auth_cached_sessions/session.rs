use crate::auth_errors::conversion::AuthFailure;
use crate::resolved_key::auth::UserAPIKeyAuth;
use crate::user_roles::UserRole;

use super::request::{CachedSessionDependencies, CachedSessionOutcome, CachedSessionRequest};
use super::{admin, end_user, master, team, token};

pub async fn cached_session(
    deps: &CachedSessionDependencies<'_>,
    request: &CachedSessionRequest<'_>,
) -> Result<CachedSessionOutcome, Box<AuthFailure>> {
    let end_user_id = end_user::resolved_id(deps, request).await?;
    end_user::prefetch(deps, request, end_user_id.as_deref()).await;
    let (end_user_params, end_user_object) = end_user::enrich(deps, end_user_id.as_deref()).await?;
    let mut token = token::resolve(deps, request).await?;
    if let Some(current) = token.as_mut() {
        if matches!(current.extra.user_role, Some(UserRole::ProxyAdmin)) {
            admin::admit(
                deps,
                request,
                current,
                &end_user_params,
                end_user_object.as_ref(),
            )
            .await?;
            return Ok(CachedSessionOutcome {
                token,
                end_user_params,
                is_master_key_valid: false,
            });
        }
        team::refresh(deps, current).await;
    }
    let is_master_key_valid = master::is_valid(request.api_key, deps.master_key);
    Ok(CachedSessionOutcome {
        token,
        end_user_params,
        is_master_key_valid,
    })
}
