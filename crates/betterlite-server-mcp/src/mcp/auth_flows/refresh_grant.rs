use axum::http::StatusCode;
use betterlite_mcp::bridge_mint::finish::BridgeRefreshReady;
use betterlite_mcp::oauth_identity_binding::RefreshOwnership;
use betterlite_models::decisions::Json;
use secrecy::{ExposeSecret as _, SecretString};

use super::{BridgeMint, GrantContext, GrantPrep, PreparedGrant, oauth_error_reply};
use crate::mcp::oauth_routes::ports::{FlowError, FlowReply};

// The refresh arm (L1118-L1151): a bridge envelope opens before the form is built, so it never leaks upstream.
pub(crate) async fn prepare_refresh_grant<Bridge>(
    bridge: &Bridge,
    context: &GrantContext<'_>,
) -> Result<GrantPrep, FlowError>
where
    Bridge: BridgeMint,
{
    let is_bridge = context.server.is_oauth_delegate() && context.server.is_dcr_bridge();
    let bridge_ready = if is_bridge {
        match prepare_bridge_refresh(bridge, context).await {
            Ok(ready) => Some(ready),
            Err(reply) => return Ok(GrantPrep::Reply(*reply)),
        }
    } else {
        None
    };
    let (upstream_scope, mint_ready, bridge_refresh_token) = match bridge_ready {
        Some(ready) => (
            ready.upstream_scope,
            Some(ready.ready),
            Some(ready.upstream_refresh_token),
        ),
        None => (None, None, None),
    };
    let Some(upstream_refresh_token) = bridge_refresh_token
        .or_else(|| context.args.refresh_token.map(SecretString::from))
        .filter(|token| !token.expose_secret().is_empty())
    else {
        return Err(FlowError {
            status: StatusCode::BAD_REQUEST,
            detail: Json::Text("refresh_token is required for refresh_token grant".to_owned()),
        });
    };
    let refresh_ownership = refresh_ownership(is_bridge, &upstream_refresh_token);
    let refresh_scope = refresh_scope(context, upstream_scope);
    let token_data = refresh_token_data(context, upstream_refresh_token, refresh_scope.as_deref());
    Ok(GrantPrep::Ready(PreparedGrant {
        token_data,
        refresh_ownership: Some(refresh_ownership),
        bridge_identity: None,
        mint_ready,
        refresh_scope,
        is_bridge,
    }))
}

async fn prepare_bridge_refresh<Bridge>(
    bridge: &Bridge,
    context: &GrantContext<'_>,
) -> Result<BridgeRefreshReady, Box<FlowReply>>
where
    Bridge: BridgeMint,
{
    bridge
        .prepare_refresh(context.server, context.args.refresh_token)
        .await
        .map_err(|error| Box::new(oauth_error_reply(&error)))
}

fn refresh_scope(context: &GrantContext<'_>, upstream_scope: Option<String>) -> Option<String> {
    context
        .args
        .scope
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or(upstream_scope)
        .filter(|value| !value.is_empty())
}

fn refresh_ownership(is_bridge: bool, token: &SecretString) -> RefreshOwnership {
    if is_bridge {
        RefreshOwnership::Proven
    } else {
        RefreshOwnership::Presented(token.clone())
    }
}

fn refresh_token_data(
    context: &GrantContext<'_>,
    upstream_refresh_token: SecretString,
    scope: Option<&str>,
) -> Vec<(String, SecretString)> {
    let mut token_data = vec![
        ("grant_type".to_owned(), SecretString::from("refresh_token")),
        ("refresh_token".to_owned(), upstream_refresh_token),
    ];
    token_data.extend(
        context
            .token_request
            .body
            .iter()
            .map(|(key, value)| (key.clone(), value.clone())),
    );
    if let Some(request_scope) = scope {
        token_data.push(("scope".to_owned(), SecretString::from(request_scope)));
    }
    token_data
}

mod tests;
