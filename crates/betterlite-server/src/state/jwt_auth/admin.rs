use async_trait::async_trait;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_user_lookup::lookup::{UserLookup, UserLookupRequest};
use betterlite_auth::identity_grants::records::IdentityLoadError;
use betterlite_auth::jwt_provisioning::error::ProvisioningError;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_server_management::jwt_auth::admin::AdminUsers;
use std::sync::Arc;

pub(super) struct AdminReaders(pub Arc<UserLookup>);
#[async_trait]
impl AdminUsers for AdminReaders {
    async fn admin_user(
        &self,
        user_id: Option<&str>,
        user_email: Option<&str>,
    ) -> Result<Option<LiteLLMUserTable>, Box<AuthFailure>> {
        let request = UserLookupRequest {
            user_id,
            user_email,
            sso_user_id: user_id,
            user_id_upsert: false,
            check_db_only: None,
        };
        match self.0.get_user_object(request).await {
            Ok(user) => Ok(user),
            Err(error) => {
                let identity = IdentityLoadError::User(Box::new(error));
                if identity.proves_user_gone() {
                    return Ok(None);
                }
                Err(Box::new(AuthFailure::Proxy {
                    exception: ProvisioningError::Identity(identity).into_proxy_exception(),
                    invalid_virtual_key: false,
                }))
            }
        }
    }
}
