use self::live_policy::map_gate_failure;
use betterlite_auth::admitted_key::{
    admitted_key_is_active, clear_budget_reservation, key_identity,
};
use betterlite_auth::master_key_admin::{MasterKeyAdminError, master_key_admin_auth};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use http::{HeaderMap, Method};
use secrecy::SecretString;
use std::error::Error;
use std::future::Future;

pub mod envelope_match;
pub mod gate_rejection;
pub mod key_reload;
pub mod live_policy;
pub mod live_store;
pub mod owner_scim;
#[cfg(any(test, feature = "testing"))]
#[path = "live_admission/tests/testing.rs"]
pub mod testing;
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
pub enum AdmissionRejection<K, G> {
    #[error("{detail}")]
    Http { status: u16, detail: String },
    #[error("{0}")]
    Gate(#[source] G),
    #[error(transparent)]
    Subject(#[from] MasterKeyAdminError),
    #[error("{0}")]
    KeyRead(#[source] K),
}

impl<K: AdmittedKeyStore, G: AdmissionGates> LiveAdmission<K, G> {
    pub async fn reload_admitted_key(
        &self,
        key_hash: &str,
        check_db_only: bool,
    ) -> Result<UserAPIKeyAuth, AdmissionRejection<K::KeyFault, G::Rejection>> {
        if let Some(admin) = master_key_admin_auth(
            key_hash,
            self.settings.master_key.as_ref(),
            &self.settings.admin_name,
        )? {
            return Ok(admin);
        }
        if !self.store.has_database() {
            return Err(AdmissionRejection::Http {
                status: 500,
                detail: "Server misconfigured: no database connection".to_owned(),
            });
        }
        let key = self
            .store
            .key_by_hash(key_hash, check_db_only)
            .await
            .map_err(|failure| match failure {
                KeyReadFailure::Refused => AdmissionRejection::Http {
                    status: 401,
                    detail: INVALID_CREDENTIAL_DETAIL.to_owned(),
                },
                KeyReadFailure::DatabaseUnavailable { message } => AdmissionRejection::Http {
                    status: 503,
                    detail: message,
                },
                KeyReadFailure::Other(error) => AdmissionRejection::KeyRead(error),
            })?;
        if !admitted_key_is_active(&key, self.store.now()) {
            return Err(AdmissionRejection::Http {
                status: 401,
                detail: INVALID_CREDENTIAL_DETAIL.to_owned(),
            });
        }
        self.reject_if_owner_scim_deactivated(&key).await?;
        Ok(key)
    }
    // ast-grep-ignore: no-long-names
    pub async fn reject_if_owner_scim_deactivated(
        &self,
        key: &UserAPIKeyAuth,
    ) -> Result<(), AdmissionRejection<K::KeyFault, G::Rejection>> {
        let Some(user_id) = key_identity(key).user_id else {
            return Ok(());
        };
        let row = match self.store.user_by_id(user_id).await {
            Ok(row) => row,
            Err(error) => {
                tracing::debug!(error = %error, "bridge admission: user lookup failed, skipping SCIM gate");
                return Ok(());
            }
        };
        if row
            .as_ref()
            .and_then(|user| user.metadata.as_ref())
            .and_then(|metadata| metadata.0.get("scim_active"))
            == Some(&JsonData::Bool(false))
        {
            return Err(AdmissionRejection::Http {
                status: 401,
                detail: INVALID_CREDENTIAL_DETAIL.to_owned(),
            });
        }
        Ok(())
    }
    pub async fn enforce_live_policy(
        &self,
        admitted: &mut UserAPIKeyAuth,
        request: &AdmissionRequest,
    ) -> Result<(), AdmissionRejection<K::KeyFault, G::Rejection>> {
        clear_budget_reservation(admitted);
        self.gates
            .route_allowed(admitted, request)
            .map_err(map_gate_failure)?;
        self.gates
            .common_checks(admitted, request)
            .await
            .map_err(map_gate_failure)
    }
}
