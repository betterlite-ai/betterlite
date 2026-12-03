use super::access::ServerAccess;
use super::resolve::resolve_request_auth;
use super::{AuthRequest, CredentialWrites, JwtAdmission, ResolvedRequestAuth, WriteChecks};
use crate::mcp::active_subjects::SubjectStore;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::subject_state::active_key_user_id;
use http::{HeaderMap, Method};
mod tests;

impl<S, J, C, L> CredentialWrites<S, J, C, L>
where
    S: SubjectStore,
    J: JwtAdmission,
    C: WriteChecks,
    L: ServerAccess,
{
    pub async fn extract_user_id(&self, headers: &HeaderMap, method: &Method) -> Option<String> {
        let request = AuthRequest {
            headers,
            method,
            write_route: None,
        };
        match resolve_request_auth(&self.subjects, &self.jwt, request).await? {
            ResolvedRequestAuth::Jwt(identity) => identity.user_id,
            ResolvedRequestAuth::Key(key) => {
                active_key_user_id(&key, self.subjects.store.now()).map(str::to_owned)
            }
        }
    }
    // ast-grep-ignore: no-long-names - B4666 requires this public name
    pub async fn authorize_oauth_credential_request(
        &self,
        headers: &HeaderMap,
        method: &Method,
        server_id: &str,
    ) -> Option<String> {
        let route = format!("/v1/mcp/server/{server_id}/oauth-user-credential");
        let request = AuthRequest {
            headers,
            method,
            write_route: Some(&route),
        };
        let ResolvedRequestAuth::Key(key) =
            resolve_request_auth(&self.subjects, &self.jwt, request).await?
        else {
            return None;
        };
        let user =
            active_key_user_id(&key, self.subjects.store.now()).filter(|id| !id.is_empty())?;
        if self.can_store_oauth_credential(&key, server_id).await {
            Some(user.to_owned())
        } else {
            None
        }
    }
    pub async fn can_store_oauth_credential(&self, auth: &UserAPIKeyAuth, server_id: &str) -> bool {
        let route = format!("/v1/mcp/server/{server_id}/oauth-user-credential");
        if let Err(error) = self.checks.admit_write(auth, &route).await {
            tracing::debug!("OAuth credential write not authorized ({error})");
            return false;
        }
        match self.servers.can_access(auth, server_id).await {
            Ok(allowed) => allowed,
            Err(_error) => {
                tracing::debug!("OAuth credential write not authorized (server access)");
                false
            }
        }
    }
}
