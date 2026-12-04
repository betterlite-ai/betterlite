use axum::Json;
use axum::extract::{Request, State};
use axum::response::{IntoResponse as _, Response};
use betterlite_mcp::gateway_dcr::ports::{MintProxyCredential, ReloadUser};
use betterlite_mcp::gateway_dcr::single_use::ClaimBackend;
use betterlite_mcp::gateway_dcr::subject_token::ExchangeSubjectToken;

use super::{SIGNING_ALGORITHMS, resolve_document};
use crate::mcp::oauth_root::jwks_route::JWKS_PATH;
use crate::mcp::oauth_root::{JwtSigner, SharedRoot};
use crate::mcp::oauth_routes::ports::{OauthFlows, RouteAuth};
use crate::mcp::oauth_routes::wire::request_snapshot;

// The root document, with the signer's two fields appended after the document keys.
#[rustfmt::skip]
pub(crate) async fn openid_configuration<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>(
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
    let (parts, _body) = request.into_parts();
    let snapshot = request_snapshot(&parts);
    let (base_url, mut metadata) = match resolve_document(&root, &snapshot, None, None).await {
        Ok(document) => document,
        Err(failure) => return failure.into_response(),
    };
    if root.signer.jwks().is_some() {
        metadata.jwks_uri = Some(format!("{base_url}{JWKS_PATH}"));
        metadata.id_token_algorithms = Some(SIGNING_ALGORITHMS.to_vec());
    }
    Json(metadata).into_response()
}
