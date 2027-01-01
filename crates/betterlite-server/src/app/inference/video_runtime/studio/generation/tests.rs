#![cfg(test)]

use betterlite_core::api::videos_http_transport::video_config::{
    Headers, Params, VideoHttpConfig as _, VideoLogging, VideoRequestContext,
};
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use http::HeaderMap;
use serde_json::Number;

use super::{ClientError, ClientRequest, ClientSource, Failure, Field, Studio};
use betterlite_core::api::video_generation_call::ASYNC_CALL;
use betterlite_core::api::video_generation_call::VideoGenerationRequest;
use betterlite_core::api::video_generation_call::call::VideoGenerationCaller;
use betterlite_core::api::video_generation_call::call::VideoGenerationWork;
use betterlite_core::api::video_generation_call::handler::TransportGenerationHandler;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::env::TracingSink;
use betterlite_models::resolution::CatalogTables;
use betterlite_redact::secret::Redactor;
use betterlite_sdk::router_container::stack::{SessionClock, SessionIds, logging_state};
use betterlite_vertex::genai::session::logging_env;
use std::sync::Arc;
use std::time::Duration;

use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;

struct TestClients(ProxiedClient);

impl ClientSource for TestClients {
    type Client = ProxiedClient;

    fn client(&self, _request: ClientRequest<'_>) -> Result<Self::Client, ClientError> {
        Ok(self.0.clone())
    }
}

#[tokio::test]
async fn content_requires_lookup() {
    let state = state_for(&empty_config());
    let config = Studio {
        identity: &state.config.sections.studio_identity,
        vertex: &state.config.sections.vertex_credential_sources,
        clients: &TestClients(state.shared.http.clone()),
        image: None,
        headers: Headers::new(),
        overrides: Params::new(),
    };
    let context = VideoRequestContext {
        api_base: "http://localhost",
        litellm_params: &Params::new(),
        headers: &config.headers,
    };
    let input = config.transform_video_content_request("scene", None, context);
    assert!(matches!(input, Err(Failure::Lookup)));
    let reply = UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: b"frame\0two".to_vec(),
    };
    let mut log = VideoLogging::default();
    let data = config
        .transform_video_content_response(&reply, &mut log)
        .unwrap();
    assert_eq!(data, reply.body);
}

fn studio_call<'call>(
    state: &'call ServerState,
    clients: &'call TestClients,
) -> (
    VideoGenerationCaller<Studio<'call>, TransportGenerationHandler>,
    VideoGenerationRequest,
) {
    let caller = VideoGenerationCaller {
        providers: Studio {
            identity: &state.config.sections.studio_identity,
            vertex: &state.config.sections.vertex_credential_sources,
            clients,
            image: Some(serde_json::from_str(r#"{"bytesBase64Encoded":"Y2xvdWR5"}"#).unwrap()),
            headers: Headers::new(),
            overrides: serde_json::from_str(r#"{"image":{"bytesBase64Encoded":"c3Vubnk="}}"#)
                .unwrap(),
        },
        handler: TransportGenerationHandler,
        redactor: Redactor::clone(&state.redactor),
        request_timeout: Duration::from_secs(30),
        drop_params: false,
    };
    let mut request = VideoGenerationRequest::new("sky".to_owned());
    request.model = Some("veo-3.1-generate-preview".to_owned());
    request.custom_llm_provider = Some("gemini".to_owned());
    request.seconds = Some("8".to_owned());
    request.size = Some("1280x720".to_owned());
    request
        .kwargs
        .insert(ASYNC_CALL.to_owned(), Field::Bool(true));
    (caller, request)
}

#[tokio::test]
async fn studio_logging() {
    let state = state_for(&empty_config());
    let mut log = logging_state(
        "create_video",
        Some("studio"),
        &state.redactor,
        &SessionIds,
        &SessionClock::start(),
    )
    .unwrap()
    .into_inner()
    .unwrap();
    let env = logging_env(&state.redactor, &TracingSink);
    let context = LogContext {
        state: &mut log,
        env: &env,
    };
    let clients = TestClients(state.shared.http.clone());
    let (caller, request) = studio_call(&state, &clients);
    let tables = CatalogTables::new(Arc::clone(&state.shared.model_cost));
    let snapshot = tables.model_cost.load();
    // The SDK updates the request log before returning the provider future.
    assert!(matches!(
        caller.video_generation(request, None, &tables.context(&snapshot), context),
        Ok(VideoGenerationWork::Pending(_))
    ));
    check_studio_log(&log.optional_params);
    check_studio_log(&log.litellm_params);
}

fn check_studio_log(params: &Params) {
    let image: Field = serde_json::from_str(r#"{"bytesBase64Encoded":"c3Vubnk="}"#).unwrap();
    assert_eq!(params["image"], image);
    assert_eq!(
        params["durationSeconds"],
        Field::Number(Number::from(8_i64))
    );
    assert_eq!(params["aspectRatio"], Field::Text("16:9".to_owned()));
    assert_eq!(params["resolution"], Field::Text("720p".to_owned()));
    assert!(!params.contains_key("seconds"));
    assert!(!params.contains_key("size"));
}
