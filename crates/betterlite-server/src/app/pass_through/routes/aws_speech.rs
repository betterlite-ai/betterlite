pub mod adapters;
pub mod speech;

mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{MatchedPath, Request, State};
use axum::http::StatusCode;
use axum::http::header::ALLOW;
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse as _, Response};
use axum::routing::head;
use betterlite_auth::passthrough::caller_headers::header_sets::MAPPED_ROUTE_CALLER_KEY_HEADER;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_bedrock::signing::executor::{AWS_SIGNING_MAX_THREADS, AwsSigningExecutor};
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_passthrough::passthrough_speech_routes::{
    AZURE_SPEECH_ROOT, AZURE_SPEECH_ROUTE, TRANSCRIBE_ROUTE, TRANSCRIBE_SDK_ROUTE,
};
use opentelemetry::context::FutureExt as _;
use tokio::sync::Semaphore;

use self::adapters::{Answered, AnsweredProcessor, LiveRegions, RouterCatalog};
use self::speech::speech_router;
use super::deps::{PassThroughState, RequestRoutes};
use crate::app::pass_through::IntakeDone;
use crate::app::pass_through::configured::answers::exception_response;
use crate::app::pass_through::ports::BedrockCountTokens;
use crate::bedrock_comprehend_routes::ports::{CallerFilterSettings, SystemClock};
use crate::bedrock_comprehend_routes::{
    BEDROCK_ROUTE, BedrockComprehendDeps, COMPREHEND_OPERATION_ROUTE, COMPREHEND_SDK_ROUTE, router,
};
use crate::passthrough_route_factory::read_request_body;
use crate::state::ServerState;

const AGENT_RUNTIME_SETTING: &str = "disable_bedrock_agent_runtime_passthrough";

// FastAPI checks the method before key auth and adds no HEAD to GET.
pub(crate) fn methods(path: &MatchedPath) -> Option<&'static [&'static str]> {
    match path.as_str() {
        BEDROCK_ROUTE | AZURE_SPEECH_ROUTE | AZURE_SPEECH_ROOT => {
            Some(&["GET", "POST", "PUT", "DELETE", "PATCH"])
        }
        COMPREHEND_OPERATION_ROUTE
        | COMPREHEND_SDK_ROUTE
        | TRANSCRIBE_ROUTE
        | TRANSCRIBE_SDK_ROUTE => Some(&["POST"]),
        _ => None,
    }
}

// B3621's and B3625's routers, inside the auth layers the app puts around every family
pub fn mount(router_in: Router, ps: &PassThroughState) -> Router {
    let shared = &ps.routes.server.shared;
    let agent_runtime_disabled = ps
        .config
        .sections
        .passthrough_request_policies
        .bedrock_agent_runtime_disabled;
    let regions = Arc::new(LiveRegions {
        secrets: shared.live_secrets.clone(),
        tasks: shared.http.tracker.clone(),
        slots: Arc::new(Semaphore::new(AWS_SIGNING_MAX_THREADS)),
    });
    // run_aws_signing's one bounded pool, shared by every signing route of this mount
    let signing = Arc::new(AwsSigningExecutor::default());
    let deps = BedrockComprehendDeps::<Answered> {
        processor: Arc::new(AnsweredProcessor {
            processor: Arc::clone(&ps.pipeline.processor),
        }),
        router: Some(Arc::new(RouterCatalog {
            views: Arc::clone(&shared.router_views),
        })),
        tokens: Arc::<BedrockCountTokens>::clone(&ps.ports.count_tokens),
        routes: Arc::<RequestRoutes>::clone(&ps.routes),
        credentials: Arc::new(shared.aws_credentials.clone()),
        signing: Arc::clone(&signing),
        clock: Arc::new(SystemClock),
        environment: Arc::<LiveRegions>::clone(&regions),
        general_settings: BTreeMap::from([(
            AGENT_RUNTIME_SETTING.to_owned(),
            JsonValue::Bool(agent_runtime_disabled),
        )]),
        filters: caller_filters(&ps.routes.server),
    };
    let bedrock_routes = router(Arc::new(deps))
        .route_layer(from_fn_with_state(regions, with_live_regions))
        .merge(speech_router(ps, signing))
        .route(BEDROCK_ROUTE, head(refused))
        .method_not_allowed_fallback(refused);
    router_in.merge(bedrock_routes)
}

async fn with_live_regions(
    State(regions): State<Arc<LiveRegions>>,
    path: MatchedPath,
    mut request: Request,
    next: Next,
) -> Response {
    // Configured public routes skip key auth and arrive with a live upload.
    if request.extensions().get::<UserAPIKeyAuth>().is_none() {
        match read_request_body(&mut request).await {
            Ok(bytes) => *request.body_mut() = Body::from(bytes),
            Err(failure) => return exception_response(&failure),
        }
    }
    if let Some(IntakeDone(done)) = request.extensions_mut().remove::<IntakeDone>() {
        done.notify_one();
    }
    let context = regions.snapshot(path.as_str() == BEDROCK_ROUTE).await;
    next.run(request).with_context(context).await
}

// Keep the same Allow header when mounted without the proxy's admission layer.
async fn refused(path: MatchedPath) -> Response {
    let allowed = methods(&path).unwrap_or_default();
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(ALLOW, allowed.join(", "))],
    )
        .into_response()
}

// what _caller_headers_without_litellm_secrets drops: the master key, the operator's key header names and the authenticated secrets
fn caller_filters(server: &ServerState) -> CallerFilterSettings {
    let headers = &server.config.sections.auth_headers;
    let endpoint_headers = headers
        .pass_through_endpoints
        .iter()
        .flatten()
        .filter_map(|endpoint| {
            endpoint
                .headers
                .as_ref()?
                .get(MAPPED_ROUTE_CALLER_KEY_HEADER)
        })
        // the filter reads only the caller-key header name, so the other declared values, secrets among them, stay out
        .map(|name| {
            JsonObject::from([(
                MAPPED_ROUTE_CALLER_KEY_HEADER.to_owned(),
                Json::Text(name.clone()),
            )])
        })
        .collect();
    CallerFilterSettings {
        master_key: server.config.general_settings.master_key.clone(),
        auth_mode: server.auth_backend_dispatch.settings.flags,
        custom_auth_configured: server.virtual_key_auth.custom.is_some(),
        litellm_key_header_name: headers.custom_key_header_name.clone(),
        endpoint_headers,
    }
}
