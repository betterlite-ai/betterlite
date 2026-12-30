use axum::extract::{Request, State};
use axum::response::Response;
use betterlite_mcp::gateway_dcr::ports::{MintProxyCredential, ReloadUser};
use betterlite_mcp::gateway_dcr::single_use::ClaimBackend;
use betterlite_mcp::gateway_dcr::subject_token::ExchangeSubjectToken;
use betterlite_mcp::gateway_token::revocation::{RevokeRequest, revoke_refresh_token};
use chrono::Utc;
use futures_util::future::BoxFuture;

use super::reply::token_reply_response;
use super::{required_form, signing_setup};
use crate::mcp::oauth_root::{JwtSigner, RootState};
use crate::mcp::oauth_routes::ports::{OauthFlows, RouteAuth};
use betterlite_server_base::request_form::last_value;

// The form parse and FastAPI's required fields, then B4676's revocation.
#[rustfmt::skip]
pub(crate) fn revoke_endpoint<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>(
    State(root): RootState<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>,
    request: Request,
) -> BoxFuture<'static, Response>
where
    Flows: OauthFlows + 'static,
    Signer: JwtSigner + 'static,
    Guard: ClaimBackend + 'static,
    Reload: ReloadUser + 'static,
    Mint: MintProxyCredential + 'static,
    Subject: ExchangeSubjectToken<Context> + Send + Sync + 'static,
    Context: Send + Sync + 'static,
    Auth: RouteAuth + 'static,
{
    Box::pin(async move {
        let form = match required_form(request, &["token", "client_id"]).await {
            Ok(form) => form,
            Err(response) => return *response,
        };
        let revocation = RevokeRequest {
            token: last_value(&form, "token").unwrap_or_default(),
            client_id: Some(last_value(&form, "client_id").unwrap_or_default()),
        };
        let setup = signing_setup(root.master_key.as_ref(), &root.signing);
        let reply = revoke_refresh_token(&revocation, &setup, &root.guard, &root.cipher, root.clock.now().with_timezone(&Utc)).await;
        token_reply_response(reply)
    })
}
