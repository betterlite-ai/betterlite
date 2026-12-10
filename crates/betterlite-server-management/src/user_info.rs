pub mod admin;
pub mod error;
pub mod keys;
pub mod metadata;
pub mod source;
pub mod teams;
pub mod v1;
pub mod v2;

mod tests;

use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, user_api_key_has_admin_view};
use betterlite_server_base::team_access::caller::TeamCaller;

use crate::user_info::error::UserInfoError;
use crate::user_info::keys::KeyOptions;

// the resolved caller facts both endpoints read: the id, the admin-view role and the team roster view
pub struct UserInfoRequest {
    pub user_id: Option<String>,
    pub team_caller: TeamCaller,
    pub caller_id: Option<String>,
    pub admin_view: bool,
    pub master_key_hash: Option<String>,
    pub disable_master_key_return: bool,
}

impl UserInfoRequest {
    pub fn new(user_id: Option<String>, caller: &UserAPIKeyAuth) -> Result<Self, UserInfoError> {
        let team_caller = TeamCaller::try_from(caller)
            .map_err(|error| UserInfoError::Caller(error.to_string()))?;
        Ok(Self {
            user_id,
            caller_id: team_caller.user_id.clone(),
            admin_view: user_api_key_has_admin_view(caller),
            team_caller,
            master_key_hash: None,
            disable_master_key_return: false,
        })
    }

    #[must_use]
    pub fn with_master_key(
        mut self,
        hash: Option<String>,
        disable_master_key_return: bool,
    ) -> Self {
        self.master_key_hash = hash;
        self.disable_master_key_return = disable_master_key_return;
        self
    }

    #[must_use]
    pub fn key_options(&self) -> KeyOptions<'_> {
        KeyOptions {
            master_key_hash: self.master_key_hash.as_deref(),
            disable_master_key_return: self.disable_master_key_return,
        }
    }
}

// _enforce_user_info_access: null passes, an admin-view role passes, an exact own id passes
pub fn enforce_user_info_access(
    user_id: Option<&str>,
    request: &UserInfoRequest,
) -> Result<(), UserInfoError> {
    let Some(user_id) = user_id else {
        return Ok(());
    };
    if request.admin_view {
        return Ok(());
    }
    if Some(user_id) == request.caller_id.as_deref() {
        return Ok(());
    }
    Err(UserInfoError::Forbidden {
        user_id: user_id.to_owned(),
        caller: request
            .caller_id
            .clone()
            .unwrap_or_else(|| String::from("None")),
    })
}
