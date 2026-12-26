use betterlite_auth::identity::MicrosoftInteractiveSubject;
use betterlite_auth::oauth_client::document::OAuthUserInfo;
use betterlite_auth::oauth_client::exchange::{CallbackRequest, ExchangeRequest, exchange};
use betterlite_auth::oauth_client::microsoft::microsoft_sso_client;
use betterlite_auth::sso_types::identity::OpenIdIdentity;
use betterlite_auth::sso_types::roles::{highest_privilege_role, role_from_name};
use betterlite_config::microsoft_login::Settings as Attributes;
use betterlite_config::sections::microsoft_sso::Settings;
use betterlite_models::controls::json_value::JsonValue;

use crate::microsoft_group_sync::GRAPH_API_RESPONSE_KEY;
use crate::microsoft_group_sync::service::GraphSync;
use crate::sso_identity_bridge::microsoft_subject::microsoft_interactive_subject;

use self::error::MicrosoftLoginError;
use self::profile::{openid_from_response, text_field};
use self::roles::app_roles_from_id_token;

pub mod error;
pub mod profile;
pub mod roles;
mod tests;

pub struct LoginConfig<'config> {
    pub sso: &'config Settings,
    pub attributes: &'config Attributes,
    pub client_id: &'config str,
    pub redirect_url: &'config str,
}

#[derive(Debug, Default)]
pub struct LoginContext {
    pub interactive_subject: Option<MicrosoftInteractiveSubject>,
}

#[derive(Debug)]
pub enum LoginResponse {
    Converted(Box<OpenIdIdentity>),
    Raw(OAuthUserInfo),
}

pub async fn microsoft_callback(
    graph: &GraphSync<'_>,
    config: &LoginConfig<'_>,
    callback: CallbackRequest<'_>,
    context: &mut LoginContext,
    raw: bool,
) -> Result<LoginResponse, MicrosoftLoginError> {
    let client = microsoft_sso_client(config.sso, config.client_id, config.redirect_url)?;
    if config.sso.tenant.is_none() {
        return Err(MicrosoftLoginError::MissingTenant);
    }
    let request = ExchangeRequest {
        callback,
        redirect_uri: Some(config.redirect_url),
        include_client_id: true,
    };
    let exchanged = exchange(&client.oauth, graph.transport, &client.discovery, &request).await?;
    let team_ids = graph
        .get_user_groups_from_graph_api(Some(&exchanged.tokens.access_token))
        .await;
    let app_roles = app_roles_from_id_token(exchanged.tokens.id_token.as_ref());
    finish_login(
        config,
        exchanged.userinfo,
        team_ids,
        app_roles,
        (context, raw),
    )
}

fn finish_login(
    config: &LoginConfig<'_>,
    mut userinfo: OAuthUserInfo,
    team_ids: Vec<String>,
    app_roles: Vec<String>,
    mode: (&mut LoginContext, bool),
) -> Result<LoginResponse, MicrosoftLoginError> {
    let (context, raw) = mode;
    if raw {
        userinfo.fields.insert(
            GRAPH_API_RESPONSE_KEY.to_owned(),
            JsonValue::Array(team_ids.into_iter().map(JsonValue::Text).collect()),
        );
        userinfo.fields.insert(
            "app_roles".to_owned(),
            JsonValue::Array(app_roles.into_iter().map(JsonValue::Text).collect()),
        );
        return Ok(LoginResponse::Raw(userinfo));
    }
    capture_subject(config.sso, &userinfo, context);
    let user_role =
        highest_privilege_role(app_roles.iter().filter_map(|name| role_from_name(name)));
    let identity = openid_from_response(&userinfo, config.attributes, team_ids, user_role)?;
    Ok(LoginResponse::Converted(Box::new(identity)))
}

fn capture_subject(settings: &Settings, userinfo: &OAuthUserInfo, context: &mut LoginContext) {
    let raw_id = text_field(userinfo, "id").ok().flatten();
    context.interactive_subject = microsoft_interactive_subject(
        settings.tenant.as_deref(),
        raw_id.as_deref(),
        &[
            (
                "MICROSOFT_AUTHORIZATION_ENDPOINT",
                settings.authorization_endpoint.as_deref(),
            ),
            (
                "MICROSOFT_TOKEN_ENDPOINT",
                settings.token_endpoint.as_deref(),
            ),
            (
                "MICROSOFT_USERINFO_ENDPOINT",
                settings.userinfo_endpoint.as_deref(),
            ),
        ],
    );
}
