use super::Backend;
use super::configuration::RawConfig;
use crate::google_sso::{GoogleCallback, GoogleSsoResponse, get_google_callback_response};
use crate::microsoft_group_sync::defaults::TeamDefaults;
use crate::microsoft_group_sync::service::GraphSync;
use crate::microsoft_login::{LoginContext, LoginResponse, microsoft_callback};
use crate::sso_status_debug::{error::SsoDebugError, projection::Claims};
use betterlite_auth::oauth_client::exchange::CallbackRequest;
use serde::Serialize;
use std::collections::BTreeMap;

enum ProviderResponse {
    Google(GoogleSsoResponse),
    Microsoft(LoginResponse),
}

pub(super) async fn exchange<Rows, Redis, User>(
    backend: &Backend<Rows, Redis, User>,
    config: RawConfig<'_>,
    callback: CallbackRequest<'_>,
) -> Result<Claims, SsoDebugError>
where
    Rows: Sync,
    Redis: Sync,
    User: Sync,
{
    let response = match config {
        RawConfig::Google(google) => ProviderResponse::Google(
            get_google_callback_response(
                &backend.login.transport,
                &google,
                &GoogleCallback {
                    url: callback.url,
                    sso_state_cookie: callback.sso_state_cookie,
                },
                true,
            )
            .await?,
        ),
        RawConfig::Microsoft(microsoft) => {
            let defaults = backend.graph.default_team_params.as_ref();
            let graph = GraphSync {
                transport: &backend.login.transport,
                settings: &backend.graph,
                defaults: defaults.map(TeamDefaults::Dictionary),
                teams: backend.teams.as_ref(),
            };
            ProviderResponse::Microsoft(
                microsoft_callback(
                    &graph,
                    &microsoft,
                    callback,
                    &mut LoginContext::default(),
                    true,
                )
                .await?,
            )
        }
    };
    project(response)
}

fn project(response: ProviderResponse) -> Result<Claims, SsoDebugError> {
    match response {
        ProviderResponse::Google(GoogleSsoResponse::Raw(raw))
        | ProviderResponse::Microsoft(LoginResponse::Raw(raw)) => claims(&raw),
        ProviderResponse::Google(GoogleSsoResponse::Converted(identity))
        | ProviderResponse::Microsoft(LoginResponse::Converted(identity)) => claims(&identity),
    }
}

fn claims<T>(value: &T) -> Result<Claims, SsoDebugError>
where
    T: Serialize,
{
    Ok(Claims {
        parsed_by_proxy: serde_json::from_value(serde_json::to_value(value)?)?,
        raw_claims: BTreeMap::new(),
        access_token_claims: BTreeMap::new(),
    })
}
