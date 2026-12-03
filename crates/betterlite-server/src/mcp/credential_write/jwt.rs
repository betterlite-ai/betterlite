use super::{AuthRequest, JwtAdmission, JwtFault, JwtKeyMapping, ResolvedRequestAuth};
use crate::mcp::active_subjects::user_reload::ActiveUserLoad as _;
use crate::mcp::active_subjects::{ActiveSubjects, SubjectStore};
use betterlite_auth::subject_state::{key_is_active, user_scim_deactivated};
use secrecy::SecretString;
mod tests;

pub async fn resolve_jwt_auth<S: SubjectStore, J: JwtAdmission>(
    subjects: &ActiveSubjects<S>,
    jwt: &J,
    token: &SecretString,
    request: AuthRequest<'_>,
) -> Option<ResolvedRequestAuth> {
    if !jwt.enabled() {
        return None;
    }
    match validated(subjects, jwt, token, request).await {
        Ok(result) => result,
        Err(error) => {
            tracing::debug!("OAuth JWT identity could not be validated ({error})");
            None
        }
    }
}
async fn validated<S: SubjectStore, J: JwtAdmission>(
    subjects: &ActiveSubjects<S>,
    jwt: &J,
    token: &SecretString,
    request: AuthRequest<'_>,
) -> Result<Option<ResolvedRequestAuth>, JwtFault> {
    if jwt.mapping_configured() {
        match jwt.map_to_key(token).await? {
            JwtKeyMapping::Rejected => return Ok(None),
            JwtKeyMapping::Mapped(key) => {
                if subjects.key_owner_deactivated(&key).await
                    || !key_is_active(&key, subjects.store.now())
                {
                    return Ok(None);
                }
                return Ok(Some(ResolvedRequestAuth::Key(key)));
            }
            JwtKeyMapping::NotMapped => {}
        }
    }
    jwt_identity(jwt, token, request).await
}
async fn jwt_identity<J: JwtAdmission>(
    jwt: &J,
    token: &SecretString,
    request: AuthRequest<'_>,
) -> Result<Option<ResolvedRequestAuth>, JwtFault> {
    if request.write_route.is_none() {
        let identity = jwt.resolve_identity(token).await?;
        if identity
            .user_object
            .as_ref()
            .is_some_and(user_scim_deactivated)
        {
            return Ok(None);
        }
        Ok(Some(ResolvedRequestAuth::Jwt(Box::new(identity))))
    } else {
        let authorized = jwt.authorize(token, request).await?;
        if authorized
            .user_object
            .as_ref()
            .is_some_and(user_scim_deactivated)
        {
            return Ok(None);
        }
        Ok(Some(ResolvedRequestAuth::Key(Box::new(authorized.key))))
    }
}
