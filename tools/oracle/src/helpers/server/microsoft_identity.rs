use std::collections::BTreeMap;

use betterlite_auth::oauth_client::document::OAuthUserInfo;
use betterlite_auth::sso_types::roles::{highest_privilege_role, role_from_name};
use betterlite_config::microsoft_login::load_microsoft_settings;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_management::microsoft_login::profile::openid_from_response;
use betterlite_server_management::microsoft_login::roles::app_roles_from_id_token;
use secrecy::SecretString;
use serde::Deserialize;
use serde_json::json;

mod tests;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    attributes: Attributes,
    userinfo: OAuthUserInfo,
    team_ids: Vec<String>,
    id_token: Option<SecretString>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Attributes {
    email: String,
    display_name: String,
    user_id: String,
    first_name: String,
    last_name: String,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let attributes = &input.attributes;
        let environment = [
            ("EMAIL", &attributes.email),
            ("DISPLAY_NAME", &attributes.display_name),
            ("ID", &attributes.user_id),
            ("FIRST_NAME", &attributes.first_name),
            ("LAST_NAME", &attributes.last_name),
        ]
        .map(|(name, value)| (format!("MICROSOFT_USER_{name}_ATTRIBUTE"), value.clone()));
        let settings = load_microsoft_settings(&BTreeMap::from(environment));
        let app_roles = app_roles_from_id_token(input.id_token.as_ref());
        let role = highest_privilege_role(app_roles.iter().filter_map(|name| role_from_name(name)));
        let identity =
            openid_from_response(&input.userinfo, &settings, input.team_ids.clone(), role)
                .or_value_error()?;
        Ok(json!({"app_roles": app_roles, "identity": identity}))
    }
}
