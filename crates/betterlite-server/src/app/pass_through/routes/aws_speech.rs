pub mod adapters;

mod tests;

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use axum::Router;
use axum::extract::{MatchedPath, Request, State};
use axum::http::StatusCode;
use axum::http::header::ALLOW;
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse as _, Response};
use axum::routing::head;
use betterlite_auth::passthrough::caller_headers::header_sets::MAPPED_ROUTE_CALLER_KEY_HEADER;
use betterlite_bedrock::signing::executor::AwsSigningExecutor;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use self::adapters::{Answered, AnsweredProcessor, LiveRegions, RouterCatalog};
use super::deps::{PassThroughState, RequestRoutes};
use crate::app::pass_through::ports::BedrockCountTokens;
use crate::bedrock_comprehend_routes::ports::{CallerFilterSettings, SystemClock};
use crate::bedrock_comprehend_routes::{BEDROCK_ROUTE, BedrockComprehendDeps, router};
use crate::state::ServerState;

const AGENT_RUNTIME_SETTING: &str = "disable_bedrock_agent_runtime_passthrough";
// FastAPI adds no HEAD to a GET route, and its 405 names only the declared methods
const BEDROCK_ALLOW: &str = "GET, POST, PUT, DELETE, PATCH";
const COMPREHEND_ALLOW: &str = "POST";

// B3621's one router, inside the auth layers the app puts around every family
pub fn mount(router_in: Router, ps: &PassThroughState) -> Router {
    let server = &ps.routes.server;
    let shared = &server.shared;
    let agent_runtime_disabled = ps
        .config
        .sections
        .passthrough_request_policies
        .bedrock_agent_runtime_disabled;
    let regions = Arc::new(LiveRegions {
        secrets: shared.live_secrets.clone(),
        resolved: RwLock::default(),
    });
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
        // run_aws_signing's one bounded pool, shared by both signing routes of this mount
        signing: Arc::new(AwsSigningExecutor::default()),
        clock: Arc::new(SystemClock),
        environment: Arc::<LiveRegions>::clone(&regions),
        general_settings: BTreeMap::from([(
            AGENT_RUNTIME_SETTING.to_owned(),
            JsonValue::Bool(agent_runtime_disabled),
        )]),
        filters: caller_filters(server),
    };
    let served = router(Arc::new(deps))
        .route_layer(from_fn_with_state(regions, with_live_regions))
        .route(BEDROCK_ROUTE, head(refused))
        .method_not_allowed_fallback(refused);
    router_in.merge(served)
}

async fn with_live_regions(
    State(regions): State<Arc<LiveRegions>>,
    request: Request,
    next: Next,
) -> Response {
    regions.refresh().await;
    next.run(request).await
}

// set before the edge marks axum's default 405, so Allow carries the declared methods and the edge still writes the detail
async fn refused(request: Request) -> Response {
    let matched = request.extensions().get::<MatchedPath>();
    let allow = if matched.is_some_and(|path| path.as_str() == BEDROCK_ROUTE) {
        BEDROCK_ALLOW
    } else {
        COMPREHEND_ALLOW
    };
    (StatusCode::METHOD_NOT_ALLOWED, [(ALLOW, allow)]).into_response()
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
