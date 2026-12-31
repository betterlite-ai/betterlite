use std::collections::BTreeMap;
use std::mem;
use std::sync::{Arc, PoisonError};
use std::time::SystemTime;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::middleware::{Next, from_fn};
use axum::response::Response;
use axum::routing::head;
use betterlite_bedrock::aws_settings::sources::Credentials;
use betterlite_bedrock::embedding_call::Clock;
use betterlite_bedrock::signing::error::SigningError;
use betterlite_bedrock::signing::executor::AwsSigningExecutor;
use betterlite_bedrock::signing::json_post::{JsonPost, sign_aws_json_post};
use betterlite_bedrock::signing::request::AwsSignedRequest;
use betterlite_core::api::api_boundaries::{ApiLimitError, ApiLimits};
use betterlite_core::api::request_body::{DecodedJson, JsonObject, RequestBodyError};
use betterlite_http::proxy::ProxiedClient;
use betterlite_server_passthrough::passthrough_openai_routes::ports::RouteCall;
use betterlite_server_passthrough::passthrough_speech_routes::ports::{
    JobLookups, SpeechBodies, SpeechBodyError, SpeechForward, SpeechRelay,
};
use betterlite_server_passthrough::passthrough_speech_routes::{
    AZURE_SPEECH_ROOT, AZURE_SPEECH_ROUTE, SpeechRouteDeps, router,
};
use betterlite_sigv4::sign::{Signable, SigningMode, sign_request};
use betterlite_transcribe::live::exchange::PooledHttp;
use betterlite_transcribe::live::signing::AwsSigner;
use betterlite_transcribe::live::{ProbeError, TranscribeJobLookup};
use betterlite_transcribe::records::JobLookup;
use rust_decimal::Decimal;

use super::refused;
use crate::app::pass_through::IntakeDone;
use crate::app::pass_through::configured::answers::exception_response;
use crate::app::pass_through::routes::deps::runtime::shared_runtime;
use crate::app::pass_through::routes::deps::{PassThroughState, RequestRoutes};
use crate::auth::body_buffering::{BufferError, max_body_bytes, read_body};
use crate::bedrock_comprehend_routes::ports::{AwsCredentials, SystemClock};
use crate::pass_through_credentials::shared::SharedEndpointRouter;
use crate::pass_through_logging::transcribe_logging::TranscribeRates;
use crate::passthrough_route_factory::EndpointCall;
use crate::passthrough_route_factory::state::{
    PassThroughState as RequestState, set_passthrough_state,
};
use crate::passthrough_route_helpers::routes::PassThroughRoutes;
use crate::passthrough_saas_routes::forward::route_params;
use crate::request_body::decode_request_body;
use crate::state::ServerState;

const TRANSCRIBE_SERVICE: &str = "transcribe";
const S3_SERVICE: &str = "s3";

// B3625's router over the shared state, with the intake mark the admission layer waits for
pub fn speech_router(ps: &PassThroughState, signing: Arc<AwsSigningExecutor>) -> Router {
    let shared = &ps.routes.server.shared;
    let credentials = Arc::clone(&ps.registries.credentials);
    let secrets = credentials
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .secrets
        .clone();
    let signer = SpeechSigner {
        credentials: Arc::new(shared.aws_credentials.clone()),
        signing,
        clock: Arc::new(SystemClock),
    };
    let deps = SpeechRouteDeps {
        relay: Arc::new(RouteRelay {
            routes: Arc::<RequestRoutes>::clone(&ps.routes),
        }),
        bodies: Arc::new(RequestBodies),
        credentials: Arc::new(SharedEndpointRouter {
            router: credentials,
            secrets,
        }),
        signer: Arc::new(signer.clone()),
        lookups: Arc::new(RegionLookups {
            signer,
            http: shared.http.clone(),
        }),
        rates: Arc::new(RuntimeRates {
            server: Arc::clone(&ps.routes.server),
        }),
        // no config section reads general_settings.transcribe_media_buckets yet, so the bucket policy sees none
        general_settings: BTreeMap::new(),
    };
    router(deps)
        .route_layer(from_fn(intake_done))
        .route(AZURE_SPEECH_ROUTE, head(refused))
        .route(AZURE_SPEECH_ROOT, head(refused))
}

// the auth stage already buffered the upload, so the intake deadline ends where the route starts
pub(super) async fn intake_done(mut request: Request, next: Next) -> Response {
    if let Some(IntakeDone(done)) = request.extensions_mut().remove::<IntakeDone>() {
        done.notify_one();
    }
    next.run(request).await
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

// run_aws_signing: get_credentials for the region on the request task, the signature on the bounded signing pool
#[derive(Clone)]
pub struct SpeechSigner {
    pub credentials: Arc<dyn AwsCredentials>,
    pub signing: Arc<AwsSigningExecutor>,
    pub clock: Arc<dyn Clock>,
}

impl SpeechSigner {
    async fn signed<Sign>(&self, region: &str, sign: Sign) -> Result<AwsSignedRequest, ProbeError>
    where
        Sign: FnOnce(&Credentials, SystemTime) -> Result<AwsSignedRequest, SigningError>
            + Send
            + 'static,
    {
        let credentials = self
            .credentials
            .credentials(Some(region))
            .await
            .map_err(|source| ProbeError::Credentials(Box::new(source)))?;
        let now = self.clock.now();
        let signed = self
            .signing
            .run(move || sign(&credentials, now))
            .await
            .map_err(ProbeError::Signing)?;
        signed.map_err(ProbeError::Signing)
    }
}

#[async_trait]
impl AwsSigner for SpeechSigner {
    async fn sign_json_post(
        &self,
        region: &str,
        url: &str,
        body: &str,
        headers: &[(String, String)],
    ) -> Result<AwsSignedRequest, ProbeError> {
        let region_name = region.to_owned();
        let target = url.to_owned();
        let text = body.to_owned();
        let pairs = headers.to_vec();
        self.signed(region, move |credentials: &Credentials, now| {
            sign_aws_json_post(JsonPost {
                service_name: TRANSCRIBE_SERVICE,
                region: Some(&region_name),
                url: &target,
                body: &text,
                headers: &pairs,
                credentials,
                now,
            })
        })
        .await
    }

    async fn sign_s3_get(&self, region: &str, url: &str) -> Result<AwsSignedRequest, ProbeError> {
        let region_name = region.to_owned();
        let target = url.to_owned();
        self.signed(region, move |credentials: &Credentials, now| {
            let headers = sign_request(&Signable {
                method: "GET",
                url: &target,
                headers: &[],
                body: &[],
                service: S3_SERVICE,
                region: &region_name,
                credentials,
                mode: SigningMode::SigV4Auth,
                now,
            })?;
            Ok(AwsSignedRequest {
                method: "GET".to_owned(),
                url: target,
                headers,
                body: Vec::new(),
            })
        })
        .await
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
