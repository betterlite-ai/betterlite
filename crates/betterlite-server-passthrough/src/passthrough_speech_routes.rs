use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::response::Response;
use axum::routing::{MethodFilter, on, post};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_transcribe::live::signing::AwsSigner;

use crate::pass_through_credentials::PassthroughEndpointRouter;
use crate::pass_through_credentials::error::PassThroughSecretError;
use crate::pass_through_logging::transcribe_logging::TranscribeRates;
use crate::passthrough_openai_routes::helpers::{MISSING_AUTHENTICATION, internal_error};

use self::ports::{JobLookups, SpeechBodies, SpeechRelay};

pub mod azure;
pub mod ports;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
mod tests;
pub mod transcribe;

// LiteLLM's four decorators: the Azure Speech catch-all and its empty endpoint over five methods, and the two Transcribe POSTs
pub const AZURE_SPEECH_ROUTE: &str = "/azure_speech/{*endpoint}";
pub const AZURE_SPEECH_ROOT: &str = "/azure_speech/";
pub const TRANSCRIBE_ROUTE: &str = "/transcribe/{operation}";
pub const TRANSCRIBE_SDK_ROUTE: &str = "/transcribe";

const SETTINGS_UNREADABLE: &str = "the speech pass-through settings could not be read";

// Everything the speech routes read from outside, handed in once by the mount: no proxy global and no process environment
pub struct SpeechRouteDeps {
    pub relay: Arc<dyn SpeechRelay>,
    pub bodies: Arc<dyn SpeechBodies>,
    // B3602's get_credentials, and through its secrets the get_secret_str both routes read their settings with
    pub credentials: Arc<PassthroughEndpointRouter>,
    // B594's credentials for the region with B595's SigV4 signature, the same signer the job lookups use
    pub signer: Arc<dyn AwsSigner>,
    pub lookups: Arc<dyn JobLookups>,
    pub rates: Arc<dyn TranscribeRates>,
    pub general_settings: BTreeMap<String, JsonValue>,
}

// the key user_api_key_auth hands the route, and the principal B1018 and B3644 judge it by
#[derive(Clone, Copy)]
pub struct SpeechCaller<'call> {
    pub key: &'call UserAPIKeyAuth,
    pub principal: &'call Principal,
}

// the one router the aws_speech mount merges into the app inside the auth layers
pub fn router(deps: SpeechRouteDeps) -> Router {
    let azure_methods = MethodFilter::GET
        .or(MethodFilter::POST)
        .or(MethodFilter::PUT)
        .or(MethodFilter::DELETE)
        .or(MethodFilter::PATCH);
    Router::new()
        .route(AZURE_SPEECH_ROUTE, on(azure_methods, speech_handler))
        .route(AZURE_SPEECH_ROOT, on(azure_methods, speech_handler))
        .route(TRANSCRIBE_ROUTE, post(speech_handler))
        .route(TRANSCRIBE_SDK_ROUTE, post(speech_handler))
        .with_state(Arc::new(deps))
}

// one handler for the four routes: the path prefix picks the family, the captured segment the endpoint or operation
async fn speech_handler(
    State(deps): State<Arc<SpeechRouteDeps>>,
    segment: Option<Path<String>>,
    request: Request,
) -> Response {
    let Some((principal, key)) = authenticated(&request) else {
        return internal_error(MISSING_AUTHENTICATION);
    };
    let caller = SpeechCaller {
        key: &key,
        principal: &principal,
    };
    let response = Response::new(Body::empty());
    let captured = segment.map(|Path(text)| text);
    if request.uri().path().starts_with(AZURE_SPEECH_ROOT) {
        // FastAPI's path convertor reads /azure_speech/ as the empty endpoint
        let endpoint = captured.unwrap_or_default();
        return azure::azure_speech_proxy_route(&endpoint, request, response, caller, &deps).await;
    }
    let Some(operation) = captured else {
        return transcribe::transcribe_sdk_route(request, response, caller, &deps).await;
    };
    transcribe::transcribe_route(&operation, request, response, caller, &deps).await
}

// the auth stage's principal and the key it resolved, the user_api_key_dict LiteLLM passes on
fn authenticated(request: &Request) -> Option<(Principal, UserAPIKeyAuth)> {
    let context = request.extensions().get::<AuthContext>()?;
    let key = context.principal.source_key.0.clone()?;
    Some((context.principal.clone(), key))
}

// a secret manager failure escapes LiteLLM's route as an unhandled 500
fn secret_failure(error: &PassThroughSecretError) -> Response {
    tracing::error!(error = %error, "a speech pass-through setting could not be read");
    internal_error(SETTINGS_UNREADABLE)
}
