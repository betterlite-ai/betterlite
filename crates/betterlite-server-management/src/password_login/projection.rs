use super::LoginResult;
// ast-grep-ignore: no-long-names - B10118 owns this public helper.
use crate::ui_session_token::disabled_non_admin_personal_key_creation as personal_keys_disabled;
use betterlite_config::sections::Sections;
use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct UiToken<'result> {
    #[serde(flatten)]
    pub identity: &'result LoginResult,
    pub premium_user: bool,
    pub auth_header_name: Option<&'result str>,
    #[serde(rename = "disabled_non_admin_personal_key_creation")]
    pub personal_key_creation_disabled: bool,
    pub server_root_path: &'result str,
}

#[must_use]
pub fn create_ui_token_object<'result>(
    result: &'result LoginResult,
    sections: &'result Sections,
    premium_user: bool,
) -> UiToken<'result> {
    let personal_key_creation_disabled =
        personal_keys_disabled(&sections.key_access.key_generation);
    UiToken {
        identity: result,
        premium_user,
        auth_header_name: sections.password_login.auth_header.as_deref(),
        personal_key_creation_disabled,
        server_root_path: &sections.request_root_paths.server_root_path,
    }
}
