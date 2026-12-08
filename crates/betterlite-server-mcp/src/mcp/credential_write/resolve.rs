use super::jwt::resolve_jwt_auth;
use super::{AuthRequest, JwtAdmission, ResolvedRequestAuth};
use crate::mcp::active_subjects::key_reload::ActiveKeyReload as _;
use crate::mcp::active_subjects::presented_key::litellm_key_from_request;
use crate::mcp::active_subjects::{ActiveSubjects, SubjectStore};
use betterlite_auth::resolved_key::credential::is_jwt;
use secrecy::SecretString;
mod tests;

pub async fn resolve_request_auth<S, J>(
    subjects: &ActiveSubjects<S>,
    jwt: &J,
    request: AuthRequest<'_>,
) -> Option<ResolvedRequestAuth>
where
    S: SubjectStore,
    J: JwtAdmission,
{
    let token = litellm_key_from_request(request.headers);
    if is_jwt(token.as_deref()) {
        let secret = SecretString::from(token?);
        resolve_jwt_auth(subjects, jwt, &secret, request).await
    } else {
        subjects
            .resolve_active_key(request.headers)
            .await
            .ok()
            .map(|resolved| ResolvedRequestAuth::Key(Box::new(resolved.key)))
    }
}
