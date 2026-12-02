use super::{
    AdmissionGates, AdmissionRejection, AdmittedKeyStore, INVALID_CREDENTIAL_DETAIL, LiveAdmission,
};
use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::budget_permission_rows::JsonData;
mod tests;

impl<K: AdmittedKeyStore, G: AdmissionGates> LiveAdmission<K, G> {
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
}
