use betterlite_auth::oauth_client::document::OAuthUserInfo;
use betterlite_auth::sso_types::identity::OpenIdIdentity;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::microsoft_login::Settings;
use betterlite_models::controls::json_value::JsonValue;

use super::error::MicrosoftLoginError;

pub fn openid_from_response(
    response: &OAuthUserInfo,
    attributes: &Settings,
    team_ids: Vec<String>,
    user_role: Option<UserRole>,
) -> Result<OpenIdIdentity, MicrosoftLoginError> {
    let primary = text_field(response, &attributes.email)?;
    let email = match primary.filter(|value| !value.is_empty()) {
        Some(value) => Some(value),
        None => text_field(response, "mail")?,
    };
    Ok(OpenIdIdentity {
        id: text_field(response, &attributes.user_id)?,
        // B1609's normalize_email is inlined as str::to_lowercase in its converter.
        email: email.as_deref().map(str::to_lowercase),
        first_name: text_field(response, &attributes.first_name)?,
        last_name: text_field(response, &attributes.last_name)?,
        display_name: text_field(response, &attributes.display_name)?,
        picture: None,
        provider: Some("microsoft".to_owned()),
        team_ids,
        user_role,
        extra_fields: None,
    })
}

pub(super) fn text_field(
    response: &OAuthUserInfo,
    name: &str,
) -> Result<Option<String>, MicrosoftLoginError> {
    match response.fields.get(name) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::Text(text)) => Ok(Some(text.clone())),
        Some(
            JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Array(_) | JsonValue::Object(_),
        ) => Err(MicrosoftLoginError::ProfileField {
            field: name.to_owned(),
        }),
    }
}
