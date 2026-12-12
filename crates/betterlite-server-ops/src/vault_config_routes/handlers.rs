use super::{
    error::RouteError,
    operations::{self, Actor, Success},
    probe::test_connection,
    state::VaultState,
};
use crate::settings_api::audit_header::changed_by_header;
use axum::{
    Json,
    body::Bytes,
    extract::{Extension, FromRequest as _, Request, State},
    http::HeaderMap,
};
use betterlite_auth::auth_identity::{records::Principal, roles::Role};
use betterlite_openai::openai_base_config::Object;
use betterlite_server_base::{
    auth_context::AuthContext, management_guards::caller::caller_has_admin_view,
};
use betterlite_server_management::{
    config_override_support::{
        decode::decode_config_override,
        models::{ConfigOverrideSettingsResponse, OverrideKind},
    },
    sso_settings_routes::state::audit_caller_identity,
};

#[derive(Clone, Copy)]
pub(super) enum Action {
    Read,
    Save,
    Delete,
    Probe,
}

enum Command {
    Read,
    Save(Object),
    Delete,
    Probe,
}

#[derive(serde::Serialize)]
#[serde(untagged)]
pub(super) enum Reply {
    Settings(ConfigOverrideSettingsResponse),
    Success(Success),
}

pub(super) async fn handle(
    State(state): State<VaultState>,
    Extension(action): Extension<Action>,
    caller: Option<Extension<AuthContext>>,
    request: Request,
) -> Result<Json<Reply>, RouteError> {
    let Some(Extension(context)) = caller else {
        return Err(RouteError::Unauthenticated);
    };
    let actor = actor(&context.principal, request.headers());
    let command = decode(action, request).await?;
    let permitted = match action {
        Action::Read => caller_has_admin_view(&context.principal),
        Action::Save | Action::Delete | Action::Probe => {
            context.principal.roles.contains(&Role::PlatformAdmin)
        }
    };
    if !permitted {
        let reason = match action {
            Action::Read => "view config overrides",
            Action::Save => "update config overrides",
            Action::Delete => "delete config overrides",
            Action::Probe => "test Vault connection",
        };
        return Err(RouteError::Forbidden(reason));
    }
    let reply = match command {
        Command::Read => Reply::Settings(operations::read(&state).await?),
        Command::Save(values) => Reply::Success(operations::save(&state, values, &actor).await?),
        Command::Delete => Reply::Success(operations::delete(&state, &actor).await?),
        Command::Probe => Reply::Success(test_connection(&state).await?),
    };
    Ok(Json(reply))
}

async fn decode(action: Action, request: Request) -> Result<Command, RouteError> {
    match action {
        Action::Save => {
            let bytes = Bytes::from_request(request, &()).await?;
            let decoded = decode_config_override(&bytes, OverrideKind::HashicorpVault)?;
            Ok(Command::Save(decoded.values))
        }
        Action::Read => Ok(Command::Read),
        Action::Delete => Ok(Command::Delete),
        Action::Probe => Ok(Command::Probe),
    }
}

fn actor(principal: &Principal, headers: &HeaderMap) -> Actor {
    Actor {
        caller: audit_caller_identity(Some(principal)),
        changed_by: changed_by_header(headers),
    }
}
