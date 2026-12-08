pub mod access;
pub mod authorize;
pub mod jwt;
pub mod resolve;
pub(crate) mod tests;

use crate::mcp::active_subjects::{ActiveSubjects, SubjectStore};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use http::{HeaderMap, Method};
use secrecy::SecretString;
use std::future::Future;

pub struct CredentialWrites<S, J, C, L>
where
    S: SubjectStore,
{
    pub subjects: ActiveSubjects<S>,
    pub jwt: J,
    pub checks: C,
    pub servers: L,
}
#[derive(Clone, Debug)]
pub struct JwtIdentity {
    pub user_id: Option<String>,
    pub user_object: Option<LiteLLMUserTable>,
}
#[derive(Clone, Debug)]
pub enum JwtKeyMapping {
    Mapped(Box<UserAPIKeyAuth>),
    Rejected,
    NotMapped,
}
#[derive(Debug)]
pub struct AuthorizedJwt {
    pub user_object: Option<LiteLLMUserTable>,
    pub key: UserAPIKeyAuth,
}
#[derive(Debug)]
pub enum ResolvedRequestAuth {
    Key(Box<UserAPIKeyAuth>),
    Jwt(Box<JwtIdentity>),
}
#[derive(Clone, Debug, thiserror::Error)]
pub enum JwtFault {
    #[error("{kind}")]
    Validation { kind: String },
}
#[derive(Debug, thiserror::Error)]
pub enum WriteDenied {
    #[error("credential write rejected")]
    Rejected,
}
#[derive(Clone, Copy)]
pub struct AuthRequest<'request> {
    pub headers: &'request HeaderMap,
    pub method: &'request Method,
    pub write_route: Option<&'request str>,
}
pub trait JwtAdmission: Send + Sync {
    fn enabled(&self) -> bool;
    fn mapping_configured(&self) -> bool;
    fn map_to_key(
        &self,
        token: &SecretString,
    ) -> impl Future<Output = Result<JwtKeyMapping, JwtFault>> + Send;
    fn resolve_identity(
        &self,
        token: &SecretString,
    ) -> impl Future<Output = Result<JwtIdentity, JwtFault>> + Send;
    fn authorize(
        &self,
        token: &SecretString,
        request: AuthRequest<'_>,
    ) -> impl Future<Output = Result<AuthorizedJwt, JwtFault>> + Send;
}
pub trait WriteChecks: Send + Sync {
    fn admit_write(
        &self,
        auth: &UserAPIKeyAuth,
        route: &str,
    ) -> impl Future<Output = Result<(), WriteDenied>> + Send;
}
