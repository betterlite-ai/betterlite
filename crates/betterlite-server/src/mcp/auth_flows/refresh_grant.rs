use axum::http::StatusCode;
use betterlite_mcp::oauth_identity_binding::RefreshOwnership;
use betterlite_models::decisions::Json;
use secrecy::{ExposeSecret as _, SecretString};

use super::{AuthFlows, BridgeMint, GrantContext, GrantPrep, PreparedGrant, oauth_error_reply};
use crate::mcp::oauth_routes::ports::FlowError;

impl<Join, Users, Bridge, Binding, Form, Faults, Tokens, Entropy>
    AuthFlows<Join, Users, Bridge, Binding, Form, Faults, Tokens, Entropy>
where
    Bridge: BridgeMint,
{
    // The refresh arm (L1118-L1151): a bridge envelope opens before the form is built, so it never leaks upstream.
    pub(crate) async fn prepare_refresh_grant(
        &self,
        context: &GrantContext<'_>,
    ) -> Result<GrantPrep, FlowError> {
        let is_bridge = context.server.is_oauth_delegate() && context.server.is_dcr_bridge();
        let mut upstream_scope = None;
        let mut mint_ready = None;
        let mut refresh_token = context.args.refresh_token.map(SecretString::from);
        if is_bridge {
            match self
                .bridge
                .prepare_refresh(context.server, context.args.refresh_token)
                .await
            {
                Ok(ready) => {
                    upstream_scope = ready.upstream_scope;
                    refresh_token = Some(ready.upstream_refresh_token);
                    mint_ready = Some(ready.ready);
                }
                Err(error) => return Ok(GrantPrep::Reply(oauth_error_reply(&error))),
            }
        }
        let Some(refresh_token) = refresh_token.filter(|token| !token.expose_secret().is_empty())
        else {
            return Err(FlowError {
                status: StatusCode::BAD_REQUEST,
                detail: Json::Text("refresh_token is required for refresh_token grant".to_owned()),
            });
        };
        let refresh_ownership = if is_bridge {
            RefreshOwnership::Proven
        } else {
            RefreshOwnership::Presented(refresh_token.clone())
        };
        let refresh_scope = context
            .args
            .scope
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .or(upstream_scope)
            .filter(|value| !value.is_empty());
        let mut token_data = vec![
            ("grant_type".to_owned(), SecretString::from("refresh_token")),
            ("refresh_token".to_owned(), refresh_token),
        ];
        for (key, value) in &context.token_request.body {
            token_data.push((key.clone(), value.clone()));
        }
        if let Some(scope) = &refresh_scope {
            token_data.push(("scope".to_owned(), SecretString::from(scope.clone())));
        }
        Ok(GrantPrep::Ready(PreparedGrant {
            token_data,
            refresh_ownership: Some(refresh_ownership),
            bridge_identity: None,
            mint_ready,
            refresh_scope,
            is_bridge,
        }))
    }
}

mod tests;
