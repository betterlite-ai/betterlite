use betterlite_auth::master_key_admin::MasterKeyAdminError;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use http::{HeaderMap, Method};
use secrecy::SecretString;
use std::error::Error;
use std::future::Future;

pub mod envelope_match;
pub mod key_reload;
pub mod live_gates;
pub mod live_policy;
pub mod live_store;
pub mod owner_scim;
mod tests;

pub const INVALID_CREDENTIAL_DETAIL: &str = "Invalid or expired credential";

pub trait AdmittedKeyStore: Sync {
    type KeyFault: Error + 'static;
    type UserFault: Error + 'static;
    fn now(&self) -> DateTime<Utc>;
    fn has_database(&self) -> bool;
    fn key_by_hash(
        &self,
        key_hash: &str,
        check_db_only: bool,
    ) -> impl Future<Output = Result<UserAPIKeyAuth, KeyReadFailure<Self::KeyFault>>> + Send;
    fn user_by_id(
        &self,
        user_id: &str,
    ) -> impl Future<Output = Result<Option<LiteLLMUserTable>, Self::UserFault>> + Send;
}
#[derive(Debug)]
pub enum KeyReadFailure<F> {
    Refused,
    DatabaseUnavailable { message: String },
    Other(F),
}
pub trait AdmissionGates: Sync {
    type Rejection: Error + 'static;
    fn pre_db_read_checks(
        &self,
        request: &AdmissionRequest,
    ) -> impl Future<Output = Result<(), GateFailure<Self::Rejection>>> + Send;
    fn route_allowed(
        &self,
        key: &UserAPIKeyAuth,
        request: &AdmissionRequest,
    ) -> Result<(), GateFailure<Self::Rejection>>;
    fn common_checks(
        &self,
        key: &UserAPIKeyAuth,
        request: &AdmissionRequest,
    ) -> impl Future<Output = Result<(), GateFailure<Self::Rejection>>> + Send;
}
#[derive(Debug)]
pub enum GateFailure<G> {
    Rejected(G),
    BudgetExceeded { status: u16, message: String },
    DatabaseUnavailable { message: String },
    Unclassified,
}
pub struct AdmissionRequest {
    pub route: String,
    pub method: Method,
    pub headers: HeaderMap,
    pub client_ip: Option<String>,
    pub body: Bytes,
}
pub struct LiveAdmission<K: AdmittedKeyStore, G: AdmissionGates> {
    pub store: K,
    pub gates: G,
    pub settings: LiveAdmissionSettings,
}
pub struct LiveAdmissionSettings {
    pub master_key: Option<SecretString>,
    pub admin_name: String,
}
impl Default for LiveAdmissionSettings {
    fn default() -> Self {
        Self {
            master_key: None,
            admin_name: LITELLM_PROXY_ADMIN_NAME.to_owned(),
        }
    }
}
#[derive(Debug, thiserror::Error)]
pub enum AdmissionRejection<K: Error + 'static, G: Error + 'static> {
    #[error("{detail}")]
    Http { status: u16, detail: String },
    #[error("{0}")]
    Gate(#[source] G),
    #[error(transparent)]
    Subject(#[from] MasterKeyAdminError),
    #[error("{0}")]
    KeyRead(#[source] K),
}
