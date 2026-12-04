use axum::extract::{Request, State};
use axum::response::Response;
use betterlite_auth::auth_errors::conversion::as_proxy_exception;
use betterlite_core::api::request_destination::RequestData;
use betterlite_mcp::gateway_dcr::ports::{MintProxyCredential, ReloadUser};
use betterlite_mcp::gateway_dcr::single_use::ClaimBackend;
use betterlite_mcp::gateway_dcr::subject_token::ExchangeSubjectToken;
use betterlite_mcp::gateway_token::introspection::introspect_gateway_token;
use chrono::Utc;
use secrecy::ExposeSecret as _;

use super::reply::token_reply_response;
use super::{required_form, signing_setup};
use crate::api::request_form::last_value;
use crate::auth::auth_key_lookup::key_headers::extract_key;
use crate::auth::auth_resource_grants::denial_response;
use crate::mcp::oauth_root::{JwtSigner, SharedRoot};
use crate::mcp::oauth_routes::ports::{OauthFlows, RouteAuth};
use crate::mcp::oauth_routes::wire::request_snapshot;

// The virtual-key dependency runs before the form is read, so no key is a 401 even with no body.
#[rustfmt::skip]
pub(crate) async fn introspect_endpoint<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>(
    State(root): State<SharedRoot<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>>,
    request: Request,
) -> Response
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
    let (parts, body) = request.into_parts();
    let snapshot = request_snapshot(&parts);
    let api_key = extract_key(&snapshot.headers).map_or_else(String::new, |key| key.expose_secret().to_owned());
    if let Err(failure) = root.route_auth.authenticate(&snapshot, &api_key, &RequestData::new()).await {
        return denial_response(as_proxy_exception(&failure).exception());
    }
    let form = match required_form(Request::from_parts(parts, body), &["token"]).await {
        Ok(form) => form,
        Err(response) => return response,
    };
    let setup = signing_setup(root.master_key.as_ref(), &root.signing);
    token_reply_response(
        introspect_gateway_token(
            last_value(&form, "token").unwrap_or_default(),
            &setup,
            &root.reload_user,
            &root.guard,
            root.clock.now().with_timezone(&Utc),
        )
        .await,
    )
}
