mod tests;

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse as _, Response};
use betterlite_guardrails::mcp_jwt_signer::jwks_document::JwksDocument;
use betterlite_mcp::gateway_dcr::ports::{MintProxyCredential, ReloadUser};
use betterlite_mcp::gateway_dcr::single_use::ClaimBackend;
use betterlite_mcp::gateway_dcr::subject_token::ExchangeSubjectToken;
use futures_util::future::BoxFuture;

use super::{JwtSigner, RootState};
use crate::mcp::oauth_routes::ports::{OauthFlows, RouteAuth};

pub(crate) const JWKS_PATH: &str = "/.well-known/jwks.json";
// Without a signer the key set is empty and the cache short, so a signer added at runtime is seen.
const EMPTY_KEY_SET_MAX_AGE: u32 = 60;

fn with_cache_control(mut response: Response, max_age: u32) -> Response {
    let value = format!("public, max-age={max_age}");
    if let Ok(header_value) = HeaderValue::from_str(&value) {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, header_value);
    }
    response
}

#[rustfmt::skip]
pub(crate) fn jwks_json<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>(
    State(root): RootState<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>,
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
        let Some(document) = root.signer.jwks() else {
            return with_cache_control(Json(JwksDocument { keys: Vec::new() }).into_response(), EMPTY_KEY_SET_MAX_AGE);
        };
        with_cache_control(Json(document).into_response(), root.signer.jwks_max_age())
    })
}
