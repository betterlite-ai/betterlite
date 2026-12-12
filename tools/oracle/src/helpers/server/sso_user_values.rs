use std::fmt::Display;

use betterlite_auth::sso_types::identity::OpenIdIdentity;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_management::sso_user_sync::identity::{
    SsoUserIdentity, SsoUserUpdateData, build_sso_user_update_data,
};
use betterlite_server_management::sso_user_sync::values::{
    SsoUserDefinedValues, apply_user_info_values,
};
use serde::{Deserialize, Serialize};

pub(crate) struct Op;

#[derive(Deserialize)]
pub(crate) struct Input {
    #[serde(default)]
    identity: Option<IdentityInput>,
    #[serde(default)]
    user_email: Option<String>,
    #[serde(default)]
    user_info: Option<LiteLLMUserTable>,
    #[serde(default)]
    user_defined_values: Option<SsoUserDefinedValues>,
}

#[derive(Deserialize)]
pub(crate) struct IdentityInput {
    kind: IdentityKind,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    first_name: Option<String>,
    #[serde(default)]
    last_name: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    team_ids: Vec<String>,
    #[serde(default)]
    user_role: Option<UserRole>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum IdentityKind {
    Custom,
    Plain,
}

#[derive(Serialize)]
struct Output {
    update_data: Option<SsoUserUpdateData>,
    user_defined_values: Option<SsoUserDefinedValues>,
}

impl IdentityInput {
    fn openid(&self) -> OpenIdIdentity {
        OpenIdIdentity {
            id: self.id.clone(),
            email: self.email.clone(),
            first_name: self.first_name.clone(),
            last_name: self.last_name.clone(),
            display_name: self.display_name.clone(),
            picture: None,
            provider: self.provider.clone(),
            team_ids: self.team_ids.clone(),
            user_role: self.user_role,
            extra_fields: None,
        }
    }
}

fn failure<E>(error: E) -> Box<HelperError>
where
    E: Display,
{
    Box::new(HelperError {
        class: "ValidationError".to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message: error.to_string(),
    })
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Input) -> HelperResult {
        let openid = input.identity.as_ref().map(IdentityInput::openid);
        let identity = match (&openid, input.identity.as_ref()) {
            (Some(openid), Some(value)) => match &value.kind {
                IdentityKind::Custom => SsoUserIdentity::Custom(openid),
                IdentityKind::Plain => SsoUserIdentity::Plain(openid),
            },
            (None, None) => SsoUserIdentity::Absent,
            (Some(_openid), None) | (None, Some(_value)) => {
                return Err(failure("an identity needs its OpenID fields and a kind"));
            }
        };
        // an existing row reaches the update branch only, so the Python upsert is skipped without one
        let update_data = input.user_info.as_ref().map(|user| {
            build_sso_user_update_data(
                identity,
                input.user_email.as_deref(),
                user.user_alias.as_deref(),
            )
        });
        let user_defined_values =
            apply_user_info_values(input.user_info.as_ref(), input.user_defined_values.clone());
        serde_json::to_value(Output {
            update_data,
            user_defined_values,
        })
        .map_err(failure)
    }
}
