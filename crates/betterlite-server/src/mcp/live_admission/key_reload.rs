use super::{
    AdmissionGates, AdmissionRejection, AdmittedKeyStore, INVALID_CREDENTIAL_DETAIL,
    KeyReadFailure, LiveAdmission,
};
use betterlite_auth::admitted_key::admitted_key_is_active;
use betterlite_auth::master_key_admin::master_key_admin_auth;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
mod tests;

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
}
