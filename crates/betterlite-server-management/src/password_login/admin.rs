use super::error::LoginError;
use crate::key_create_caller::CreateCaller;
use crate::proxy_request_contracts::user::UpdateUserRequest;
use crate::user_update::effects::UserUpdateEffects;
use crate::user_update::service::{UpdateCaller, UpdateSettings, update_single_user};
use betterlite_auth::user_roles::UserRole;
use serde::Serialize;

pub struct AdminUpdate<'service> {
    pub settings: UpdateSettings<'service>,
    pub effects: &'service dyn UserUpdateEffects,
}

#[derive(Serialize)]
pub(super) struct AdminRequest<'request> {
    pub(super) user_id: &'request str,
    pub(super) user_role: UserRole,
}

impl AdminUpdate<'_> {
    pub async fn update(&self, user_id: &str) -> Result<(), LoginError> {
        let fields = AdminRequest {
            user_id,
            user_role: UserRole::ProxyAdmin,
        };
        let mut request: UpdateUserRequest =
            serde_json::from_str(&serde_json::to_string(&fields)?)?;
        request.fields.supplied.insert("user_role".to_owned());
        let authority = CreateCaller {
            user_role: Some(UserRole::ProxyAdmin),
            user_id: None,
            team_id: None,
            is_session_token: false,
            max_budget: None,
            user_max_budget: None,
            token: None,
            api_key: None,
            metadata: None,
            team_metadata: None,
            team_service_account: false,
        };
        let caller = UpdateCaller {
            caller: &authority,
            changed_by: None,
            password_prevalidated: false,
        };
        update_single_user(&request, &caller, &self.settings, self.effects).await?;
        Ok(())
    }
}
