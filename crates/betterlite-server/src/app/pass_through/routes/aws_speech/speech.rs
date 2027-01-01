pub mod caller;
pub mod live;
pub mod signer;

use std::mem;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::http::header::CONTENT_TYPE;
use axum::middleware::from_fn_with_state;
use axum::response::Response;
use axum::routing::head;
use betterlite_bedrock::signing::executor::AwsSigningExecutor;
use betterlite_core::api::api_boundaries::{ApiLimitError, ApiLimits};
use betterlite_core::api::request_body::{
    DecodedJson, JsonObject, RequestBodyError, is_opaque_audio_request,
};
use betterlite_http::proxy::ProxiedClient;
use betterlite_server_passthrough::passthrough_openai_routes::ports::RouteCall;
use betterlite_server_passthrough::passthrough_speech_routes::ports::{
    JobLookups, SpeechBodies, SpeechBodyError, SpeechForward, SpeechRelay,
};
use betterlite_server_passthrough::passthrough_speech_routes::{
    AZURE_SPEECH_ROOT, AZURE_SPEECH_ROUTE, SpeechRouteDeps, router,
};
use betterlite_transcribe::live::TranscribeJobLookup;
use betterlite_transcribe::live::exchange::PooledHttp;
use betterlite_transcribe::records::JobLookup;
use rust_decimal::Decimal;

use self::caller::with_caller;
use self::live::{BoundedSecrets, LiveSettings};
use self::signer::SpeechSigner;
use super::refused;
use crate::app::pass_through::configured::answers::exception_response;
use crate::app::pass_through::routes::deps::runtime::shared_runtime;
use crate::app::pass_through::routes::deps::{PassThroughState, RequestRoutes};
use crate::auth::body_buffering::{BufferError, max_body_bytes, read_body};
use crate::bedrock_comprehend_routes::ports::SystemClock;
use crate::pass_through_logging::transcribe_logging::TranscribeRates;
use crate::passthrough_route_factory::EndpointCall;
use crate::passthrough_route_factory::state::{
    PassThroughState as RequestState, set_passthrough_state,
};
use crate::passthrough_route_helpers::routes::PassThroughRoutes;
use crate::passthrough_saas_routes::forward::route_params;
use crate::request_body::decode_request_body;
use crate::state::ServerState;

// B3625's router over the shared state, behind the caller and intake layer
pub fn speech_router(ps: &PassThroughState, signing: Arc<AwsSigningExecutor>) -> Router {
    let server = &ps.routes.server;
    let signer = SpeechSigner {
        credentials: Arc::new(server.shared.aws_credentials.clone()),
        signing,
        clock: Arc::new(SystemClock),
    };
    let deps = SpeechRouteDeps {
        relay: Arc::new(RouteRelay {
            routes: Arc::<RequestRoutes>::clone(&ps.routes),
        }),
        bodies: Arc::new(RequestBodies),
        secrets: Arc::new(BoundedSecrets::over(
            Arc::clone(&ps.registries.credentials),
            server.shared.http.tracker.clone(),
        )),
        signer: Arc::new(signer.clone()),
        lookups: Arc::new(RegionLookups {
            signer,
            http: server.shared.http.clone(),
        }),
        rates: Arc::new(RuntimeRates {
            server: Arc::clone(server),
        }),
        settings: Arc::new(LiveSettings {
            server: Arc::clone(server),
        }),
    };
    router(deps)
        .route_layer(from_fn_with_state(Arc::clone(server), with_caller))
        .route(AZURE_SPEECH_ROUTE, head(refused))
        .route(AZURE_SPEECH_ROOT, head(refused))
}

// B3615's handler over the server's routes, with both request-state values set first
pub struct RouteRelay {
    pub routes: Arc<dyn PassThroughRoutes>,
}

#[async_trait]
impl SpeechRelay for RouteRelay {
    async fn relay(&self, forward: SpeechForward, call: RouteCall<'_>) -> Response {
        let state = RequestState {
            custom_body: forward.custom_body.map(|body| body.into_iter().collect()),
            raw_body: Some(forward.raw_body),
            deployment_model_info: None,
        };
        set_passthrough_state(call.request.extensions_mut(), state);
        let content_type = call
            .request
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        // the auth cache holds {} for opaque audio, so the handler parses nothing and sends the raw-body state
        if is_opaque_audio_request(call.request.uri().path(), content_type) {
            *call.request.body_mut() = Body::empty();
        }
        let route = forward.params;
        // neither speech route passes is_streaming_request, so the handler decides it
        let params = route_params(
            route.endpoint,
            route.target,
            route.custom_headers,
            route.custom_llm_provider.as_deref(),
            None,
        );
        let endpoint = EndpointCall {
            request: call.request,
            response: call.response,
            auth: call.key,
            subpath: None,
        };
        match self.routes.call_route(params, endpoint).await {
            Ok(relayed) => relayed,
            Err(exception) => exception_response(&exception),
        }
    }
}

// B1100's reads over the body the auth stage put back, restored again for the handler
pub struct RequestBodies;

#[async_trait]
impl SpeechBodies for RequestBodies {
    async fn raw_body(&self, request: &mut Request) -> Result<Bytes, SpeechBodyError> {
        let limit = max_body_bytes(request);
        let upload = mem::take(request.body_mut());
        let bytes =
            read_body(upload, limit)
                .await
                .map_err(|error| match error {
                    BufferError::TooLarge { observed } => SpeechBodyError::Json(
                        RequestBodyError::Limit(ApiLimitError::JsonTooLarge { observed, limit }),
                    ),
                    BufferError::Unreadable(source) => SpeechBodyError::Unreadable(source),
                })?;
        *request.body_mut() = Body::from(bytes.clone());
        Ok(bytes)
    }

    // request.json() reads the bytes whatever the content type says
    async fn json_body(&self, request: &mut Request) -> Result<JsonObject, SpeechBodyError> {
        let bytes = self.raw_body(request).await?;
        match decode_request_body(&bytes, &ApiLimits::default())? {
            DecodedJson::Parsed { body, .. } => Ok(body),
            DecodedJson::Unreadable(_utf8) => {
                Err(SpeechBodyError::Json(RequestBodyError::InvalidJson))
            }
        }
    }
}

// transcribe_job_lookup(aws_region_name): B3645's lookup over the route's signer and the pooled client
pub struct RegionLookups {
    pub signer: SpeechSigner,
    pub http: ProxiedClient,
}

impl JobLookups for RegionLookups {
    // the lookup only reaches the live Transcribe host, which no unit test can observe
    #[cfg_attr(test, mutants::skip)]
    fn job_lookup(&self, region: &str) -> Box<dyn JobLookup> {
        let http = PooledHttp {
            client: self.http.clone(),
        };
        Box::new(TranscribeJobLookup::new(region, self.signer.clone(), http))
    }
}

// B8931's speech_rates, read per request so the runtime the first pass-through call builds is the one asked
pub struct RuntimeRates {
    pub server: Arc<ServerState>,
}

impl TranscribeRates for RuntimeRates {
    fn cost_per_second(&self) -> Option<Decimal> {
        match shared_runtime(&self.server) {
            Ok(runtime) => runtime.speech_rates.cost_per_second(),
            Err(error) => {
                tracing::error!(%error, "the pass-through runtime did not build, so Transcribe has no rate");
                None
            }
        }
    }
}
