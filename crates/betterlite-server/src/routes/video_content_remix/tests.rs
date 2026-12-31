#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::vector_store_http_write::service::WriteRequest;
use betterlite_core::api::video_generation_call::providers::VideoGenerationProviders as _;
use betterlite_core::api::video_remix_call::config::VideoConfigLookup as _;
use betterlite_core::api::video_remix_list_transport::{
    client::{VideoClientSource as _, VideoSyncClient as _},
    config::VideoRemixListConfig,
    records as remix,
};
use betterlite_core::api::video_router_calls::calls::VideoRouterError;
use betterlite_core::api::video_router_calls::types::{VideoCallArgs, VideoReply};
use betterlite_core::api::video_selection::VideoConfigTag;
use betterlite_core::api::video_status_transport::{
    config::{VideoErrorClasses, VideoStatusConfig},
    records as status,
};
use betterlite_core::api::videos_http_transport::video_config::{
    Headers, Params, VideoEnvironment, VideoHttpConfig, VideoLogging, VideoReply as HttpReply,
    VideoRequestContext,
};
use betterlite_core::operation::video_content::VideoContentRequest;
use betterlite_http::proxy::{
    UpstreamResponse, outbound::RequestBody, transport_error::TransportError,
};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Captured;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_openai::edenai_common::EdenAiEnv;
use betterlite_openai::openai_video_identifiers::ids::encode_video_id_with_provider;
use betterlite_openai::stream::SseParser;
use betterlite_openai::videos::VideoOptions;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::SecretString;
use serde_json::Number;
use tower::ServiceExt as _;

use super::creation::{Creator, Creators, HostedVllm};
use super::queue::Eden;
use super::{caller, openai::Failure, sdk::NoBlockingClient, services};
use crate::api::video_content_remix_routes::tests::captured;
use crate::app::inference::video_runtime::VideoRuntime;
use crate::app::inference::video_runtime::tests::{record_secret_reads, video_router};
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::PreCallInput;
use crate::proxy_router::router::ProxyRouter;
use crate::routes::tests::{router, state_for, state_in};
use crate::state::ServerState;
use betterlite_http_fixture::error::FixtureError;

fn team_config(name: &str, base: &str) -> Config {
    let source = format!(
        "model_list:\n  - model_name: '{name}'\n    litellm_params: {{model: openai/sora-2, api_key: deployed, api_base: '{base}', timeout: 120}}\n    model_info: {{id: fixed}}\n"
    );
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .unwrap()
}

fn configured(name: &str) -> Arc<ServerState> {
    let config = team_config(name, "https://deployment.test");
    let server = state_for(&config);
    install_team(&server, &config);
    server
}

fn install_team(state: &ServerState, config: &Config) {
    let mut parts = RouterParts::from_config(config, false, RouterConstruction::default());
    let info = &mut parts.entries.first_mut().unwrap().model_info;
    info.insert("team_id".to_owned(), Json::Text("studio".to_owned()));
    info.insert(
        "team_public_model_name".to_owned(),
        Json::Text("public".to_owned()),
    );
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
}

#[test]
fn installed_router_reads_no_secrets() {
    let state = configured("cinema");
    let runtime = VideoRuntime::build(&state).unwrap().unwrap();
    let recorder = record_secret_reads(&state);
    let routes = services(&state, &Ok(Some(runtime)));
    assert_eq!(
        (routes.resolve)("fixed").unwrap().as_deref(),
        Some("cinema")
    );
    let reads = recorder.0.lock().unwrap();
    assert!(reads.is_empty(), "services read secrets: {reads:?}");
}

async fn job(name: &str) -> VideoContentRequest {
    let server = configured(name);
    let identity = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    bound_job(&server, &identity).await
}

async fn bound_job(server: &Arc<ServerState>, identity: &UserAPIKeyAuth) -> VideoContentRequest {
    let runtime = VideoRuntime::build(server).unwrap().unwrap();
    let routes = services(server, &Ok(Some(runtime)));
    let (parts, _) = Request::builder()
        .uri("/videos/video_123/content")
        .body(Body::empty())
        .unwrap()
        .into_parts();
    let mut data = VideoOptions::new();
    data.insert("video_id".to_owned(), JsonValue::from("video_123"));
    let input = PreCallInput {
        data,
        request: &parts,
        key: identity,
        route_type: RouteType::VideoContent,
        model: None,
        version: None,
        skip_guardrails: false,
    };
    let output = routes.step.pre_call(input).await.unwrap();
    (routes.bind)(output, identity).unwrap()
}

#[tokio::test]
async fn catalog_visibility() {
    let request = job("cinema").await;
    assert!(!request.admin_without_team);
    let view = request.view.unwrap();
    assert!(view.is_recognized_model("fixed"));
    assert!(!view.is_recognized_model("absent"));
    assert!(view.model_names_has("cinema"));
    assert!(!view.model_names_has("absent"));
    assert!(view.team_public_model_names_has("public"));
    assert!(!view.team_public_model_names_has("cinema"));
    assert_eq!(
        view.map_team_model("public", "studio").as_deref(),
        Some("public")
    );
    assert_eq!(view.map_team_model("public", "outsider"), None);
    assert!(!view.pass_through_all_models());
    assert!(!view.has_default_or_pattern());
    assert!(view.deployment_names_has("openai/sora-2"));
    assert!(!view.deployment_names_has("absent"));
    assert!(job("film-*").await.view.unwrap().has_default_or_pattern());
}

fn args(specific_deployment: bool) -> VideoCallArgs {
    VideoCallArgs {
        fields: VideoOptions::new(),
        uploads: Vec::new(),
        specific_deployment,
    }
}

#[rstest]
#[case::owner(r#"{"team_id":"studio"}"#, "public", true)]
#[case::admin(r#"{"user_role":"proxy_admin"}"#, "public", true)]
#[case::unscoped("{}", "public", false)]
#[case::other(r#"{"team_id":"other"}"#, "public", false)]
#[case::group(r#"{"team_id":"other"}"#, "cinema", false)]
#[case::specific("{}", "openai/sora-2", false)]
#[case::id("{}", "fixed", false)]
#[case::foreign_id(r#"{"team_id":"other"}"#, "fixed", false)]
#[case::owner_id(r#"{"team_id":"studio"}"#, "fixed", true)]
#[tokio::test]
async fn deployment_team_boundary(#[case] team: &str, #[case] model: &str, #[case] allowed: bool) {
    let upstream = serve(
        reply("200 OK", &[("content-type", "video/mp4")], "clip"),
        Duration::ZERO,
    )
    .unwrap();
    let config = team_config("cinema", &format!("http://{}", upstream.address));
    let server = state_for(&config);
    install_team(&server, &config);
    let fields = serde_json::from_str(team).unwrap();
    let identity = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    let request = bound_job(&server, &identity).await;
    let calls = request.router.unwrap();
    let input = VideoCallArgs {
        fields: request.fields,
        ..args(model == "openai/sora-2")
    };
    let result = calls.avideo_content(model, input).await;
    if allowed {
        assert_eq!(result.unwrap(), VideoReply::Bytes(b"clip".to_vec()));
        let sent = captured(upstream).await.unwrap();
        assert_eq!(sent.line, "GET /videos/video_123/content HTTP/1.1");
        assert!(
            sent.head
                .to_ascii_lowercase()
                .contains("authorization: bearer deployed")
        );
    } else {
        let _denied = result.unwrap_err();
        assert!(matches!(
            captured(upstream).await,
            Err(FixtureError::NoRequest)
        ));
    }
}

#[rstest]
#[case::admin(r#"{"user_role":"proxy_admin"}"#, "global")]
#[case::owner(r#"{"team_id":"studio"}"#, "deployed")]
#[tokio::test]
async fn shared_public_name(#[case] key: &str, #[case] expected: &str) {
    let upstream = serve(
        reply("200 OK", &[("content-type", "video/mp4")], "clip"),
        Duration::ZERO,
    )
    .unwrap();
    let mut config = team_config("cinema", &format!("http://{}", upstream.address));
    let mut global = config.model_list.first().unwrap().clone();
    global.model_name = "public".to_owned();
    global.model_info.id = Some("shared".to_owned());
    global.litellm_params.api_key = Some(SecretString::from("global"));
    config.model_list.push(global);
    let server = state_for(&config);
    install_team(&server, &config);
    let fields = serde_json::from_str(key).unwrap();
    let identity = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    let request = bound_job(&server, &identity).await;
    let input = VideoCallArgs {
        fields: request.fields,
        ..args(false)
    };
    let reply_body = request
        .router
        .unwrap()
        .avideo_content("public", input)
        .await
        .unwrap();
    assert_eq!(reply_body, VideoReply::Bytes(b"clip".to_vec()));
    let wire = captured(upstream).await.unwrap();
    assert!(
        wire.head
            .to_ascii_lowercase()
            .contains(&format!("authorization: bearer {expected}"))
    );
}

#[test]
fn null_base_selects_default() {
    let server = configured("cinema");
    let runtime = caller(&server).unwrap();
    let fields = serde_json::from_str(r#"{"api_key":"sk-client","api_base":null}"#).unwrap();
    assert_default_destination(&runtime.providers, &fields);
}

fn assert_default_destination(provider: &dyn VideoRemixListConfig, fields: &VideoOptions) {
    let base = fields.get("api_base").unwrap();
    assert!(base.is_null());
    let params: Params = transcode(fields).unwrap();
    let headers = provider.validate_environment(remix::VideoEnvironment {
        headers: &Headers::new(),
        model: "",
        api_key: None,
        litellm_params: Some(&params),
    });
    assert_eq!(headers.get("Authorization").unwrap(), "Bearer sk-client");
    let api_base = provider
        .get_complete_url("", base.as_str(), &params)
        .unwrap();
    let context = remix::VideoRequestContext {
        api_base: &api_base,
        litellm_params: &params,
        headers: &headers,
    };
    let (url, _) = provider
        .transform_video_remix_request("video_123", "new", None, context)
        .unwrap();
    assert_eq!(url, "https://api.openai.com/v1/videos/video_123/remix");
}

#[tokio::test]
async fn async_only_provider() {
    let runtime = caller(&configured("cinema")).unwrap();
    let provider = &runtime.providers;
    assert!(provider.video_config(&VideoConfigTag::OpenAi).is_some());
    assert!(provider.video_config(&VideoConfigTag::Azure).is_none());
    assert!(matches!(
        provider.sync_client(None),
        Err(Failure::Operation)
    ));
    let request = WriteRequest {
        method: Method::POST,
        url: "https://example.test/videos/video_123/remix"
            .parse()
            .unwrap(),
        query: Vec::new(),
        headers: HeaderMap::new(),
        body: RequestBody::Empty,
        timeout: None,
    };
    assert!(matches!(
        NoBlockingClient.send(request),
        Err(TransportError::Closed)
    ));
}

#[tokio::test]
async fn logging_survives_decode_and_provider_errors() {
    let direct = job("cinema").await.direct;
    let mut fields = VideoOptions::new();
    fields.insert("video_id".to_owned(), JsonValue::from("video_123"));
    fields.insert("custom_llm_provider".to_owned(), JsonValue::from("unknown"));
    let malformed = direct.remix(fields.clone()).await.unwrap_err();
    assert!(malformed.to_string().contains("prompt"));
    let unsupported = direct.content(fields.clone()).await.unwrap_err();
    assert!(unsupported.to_string().contains("unknown"));
    fields.insert("prompt".to_owned(), JsonValue::from("change"));
    let retried = direct.remix(fields).await.unwrap_err();
    assert!(retried.to_string().contains("unknown"));
}

#[tokio::test]
async fn download_and_remix_payloads() {
    let runtime = caller(&configured("cinema")).unwrap();
    let provider = &runtime.providers;
    let params = Params::new();
    let headers = Headers::new();
    let base = Some("https://example.test///");
    let content_url = VideoHttpConfig::get_complete_url(provider, "", base, &params).unwrap();
    let remix_url = VideoRemixListConfig::get_complete_url(provider, "", base, &params).unwrap();
    assert_eq!(content_url, "https://example.test/videos");
    assert_eq!(remix_url, content_url);
    let download = VideoRequestContext {
        api_base: &content_url,
        litellm_params: &params,
        headers: &headers,
    };
    let (url, fields) = provider
        .transform_video_content_request("video_123", None, download)
        .unwrap();
    assert_eq!(url, "https://example.test/videos/video_123/content");
    assert!(fields.is_empty());

    let edit = remix::VideoRequestContext {
        api_base: &remix_url,
        litellm_params: &params,
        headers: &headers,
    };
    let overlay = Params::from([
        ("prompt".to_owned(), Json::Text("replacement".to_owned())),
        ("flag".to_owned(), Json::Bool(false)),
    ]);
    let (target, body) = provider
        .transform_video_remix_request("video_123", "original", Some(&overlay), edit)
        .unwrap();
    assert_eq!(target, "https://example.test/videos/video_123/remix");
    assert_eq!(body, overlay);
}

#[tokio::test]
async fn openai_transforms() {
    let runtime = caller(&configured("cinema")).unwrap();
    let provider = &runtime.providers;
    let params = Params::new();
    let headers = Headers::new();
    let video_context = VideoRequestContext {
        api_base: "http://localhost",
        litellm_params: &params,
        headers: &headers,
    };
    let list_context = remix::VideoRequestContext {
        api_base: "http://localhost",
        litellm_params: &params,
        headers: &headers,
    };
    let (fields, files, create_url) = provider
        .transform_video_create_request("m", "text", &params, video_context)
        .unwrap();
    let expected = Params::from([
        ("model".to_owned(), Json::Text("m".to_owned())),
        ("prompt".to_owned(), Json::Text("text".to_owned())),
    ]);
    assert_eq!(fields, expected);
    assert!(files.is_empty());
    assert_eq!(create_url, "http://localhost");
    let (list_url, query) = provider
        .transform_video_list_request(remix::VideoListQuery::default(), list_context)
        .unwrap();
    assert_eq!(list_url, "http://localhost");
    assert!(query.is_empty());
}

#[tokio::test]
async fn unsupported_responses() {
    let runtime = caller(&configured("cinema")).unwrap();
    let provider = &runtime.providers;
    let reply = UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: Vec::new(),
    };
    let created = HttpReply {
        raw_response: &reply,
        logging_obj: &mut VideoLogging::default(),
        custom_llm_provider: Some("openai"),
    };
    provider
        .transform_video_create_response("m", created, None)
        .unwrap_err();
    let input = remix::VideoReply {
        raw_response: &reply,
        logging_obj: &mut remix::VideoLogging::default(),
        custom_llm_provider: Some("openai"),
    };
    provider.transform_video_list_response(input).unwrap_err();
}

fn hosted(server: &ServerState) -> Creator {
    Creator::Hosted(HostedVllm {
        openai: caller(server).unwrap().providers.clone(),
        eden: eden_video_config(),
        environment: BTreeMap::from([(
            "HOSTED_VLLM_API_BASE".to_owned(),
            "http://vllm.test/".to_owned(),
        )]),
        allowed_hosts: Vec::new(),
    })
}

#[tokio::test]
async fn hosted_vllm_is_picked_by_its_tag() {
    let server = configured("cinema");
    let Creator::Hosted(host) = hosted(&server) else {
        panic!("expected hosted")
    };
    let creators = Creators::for_call(host, 0, &Params::new());
    let tag = VideoConfigTag::HostedVllm(Some("omni".to_owned()));
    assert!(matches!(
        creators.video_config(&tag),
        Some((Creator::Hosted(_), Creator::Hosted(_)))
    ));
    assert!(matches!(
        creators.video_config(&VideoConfigTag::OpenAi),
        Some((Creator::OpenAi(_), Creator::OpenAi(_)))
    ));
    assert!(creators.video_config(&VideoConfigTag::Azure).is_none());
}

#[tokio::test]
async fn hosted_vllm_environment() {
    let creator = hosted(&configured("cinema"));
    let params = Params::from([("api_key".to_owned(), Json::Text("deployed".to_owned()))]);
    let given = Headers::from([("x-trace".to_owned(), "1".to_owned())]);
    let headers = creator.validate_environment(VideoEnvironment {
        headers: &given,
        model: "omni",
        api_key: None,
        litellm_params: Some(&params),
    });
    assert_eq!(headers.get("Authorization").unwrap(), "Bearer deployed");
    assert_eq!(headers.get("x-trace").unwrap(), "1");
    let url = creator.get_complete_url("omni", None, &params).unwrap();
    assert_eq!(url, "http://vllm.test/v1/videos");
    assert!(creator.use_multipart_form_data());
}

#[tokio::test]
async fn hosted_vllm_form() {
    let creator = hosted(&configured("cinema"));
    let params = Params::new();
    let headers = Headers::new();
    let context = VideoRequestContext {
        api_base: "http://vllm.test/v1/videos",
        litellm_params: &params,
        headers: &headers,
    };
    let extra = IndexMap::from([
        ("seed".to_owned(), Json::Number(Number::from(7_u64))),
        ("frames".to_owned(), Json::Number(Number::from(16_u64))),
    ]);
    let options = Params::from([
        ("width".to_owned(), Json::Number(Number::from(64_u64))),
        ("generate_sound".to_owned(), Json::Bool(false)),
        ("extra_params".to_owned(), Json::Object(extra)),
    ]);
    let (fields, files, base) = creator
        .transform_video_create_request("omni", "a cat", &options, context)
        .unwrap();
    let text = |value: &str| Some(Json::Text(value.to_owned()));
    assert_eq!(
        fields.keys().map(String::as_str).collect::<Vec<_>>(),
        ["model", "prompt", "width", "generate_sound", "extra_params"]
    );
    assert_eq!(fields.get("model").cloned(), text("omni"));
    assert_eq!(fields.get("width").cloned(), text("64"));
    assert_eq!(fields.get("generate_sound").cloned(), text("false"));
    assert_eq!(
        fields.get("extra_params").cloned(),
        text("{\"seed\": 7, \"frames\": 16}")
    );
    assert!(files.is_empty());
    assert_eq!(base, "http://vllm.test/v1/videos");
}

#[tokio::test]
async fn hosted_vllm_refuses_a_private_reference() {
    let creator = hosted(&configured("cinema"));
    let params = Params::new();
    let headers = Headers::new();
    let context = VideoRequestContext {
        api_base: "http://vllm.test/v1/videos",
        litellm_params: &params,
        headers: &headers,
    };
    let reference = IndexMap::from([(
        "image_url".to_owned(),
        Json::Text("http://127.0.0.1/private".to_owned()),
    )]);
    let options = Params::from([("image_reference".to_owned(), Json::Object(reference))]);
    let refused = creator.transform_video_create_request("omni", "a cat", &options, context);
    assert!(matches!(refused, Err(Failure::Hosted(_))));
}

fn eden_video_config() -> Eden {
    let runtime = caller(&configured("cinema")).unwrap();
    Eden {
        openai: runtime.providers.clone(),
        env: EdenAiEnv {
            api_base: Some("https://eden.test/v3".to_owned()),
            api_key: Some(SecretString::from("eden-key")),
            global_api_key: None,
        },
    }
}

#[test]
fn eden_video_status_complete_url() {
    let eden = eden_video_config();
    let params = Params::new();
    let base = VideoStatusConfig::get_complete_url(&eden, "", None, &params).unwrap();
    assert_eq!(base, "https://eden.test/v3/videos");
    let headers = VideoStatusConfig::validate_environment(
        &eden,
        status::VideoEnvironment {
            headers: &Headers::new(),
            model: "pruna/p-video",
            api_key: None,
            litellm_params: Some(&params),
        },
    )
    .unwrap();
    assert_eq!(headers.get("Authorization").unwrap(), "Bearer eden-key");
    let request = status::VideoRequestContext {
        api_base: &base,
        litellm_params: &params,
        headers: &headers,
    };
    let (url, query) = eden
        .transform_video_status_retrieve_request("video_lake", request)
        .unwrap();
    assert_eq!(url, "https://eden.test/v3/videos/video_lake");
    assert!(query.is_empty());
}

#[test]
fn eden_video_status_error_class_preserves_headers() {
    let eden = eden_video_config();
    let headers = Headers::from([("retry-after".to_owned(), "2".to_owned())]);
    let error = VideoErrorClasses::get_error_class(&eden, "upstream timeout", 504, &headers);
    assert_eq!(error.status_code, 504);
    assert_eq!(error.message, "upstream timeout");
    assert_eq!(error.headers, headers);
}

#[test]
fn eden_video_remix_keeps_openai_transforms() {
    let eden = eden_video_config();
    let config = eden.video_config(&VideoConfigTag::EdenAi).unwrap();
    assert_default_destination_eden(config);
    let raw = UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: br#"{"id":"video_lake","object":"video","status":"queued"}"#.to_vec(),
    };
    let response = config
        .transform_video_remix_response(remix::VideoReply {
            raw_response: &raw,
            logging_obj: &mut remix::VideoLogging::default(),
            custom_llm_provider: Some("edenai"),
        })
        .unwrap();
    assert_eq!(
        response.id,
        encode_video_id_with_provider("video_lake", "edenai", None),
    );
    let error = config.get_error_class("upstream timeout", 504, BTreeMap::new());
    assert_eq!(error.status_code, 504);
    assert_eq!(error.message, "upstream timeout");
}

fn assert_default_destination_eden(config: &dyn VideoRemixListConfig) {
    let params = Params::new();
    let headers = config.validate_environment(remix::VideoEnvironment {
        headers: &Headers::new(),
        model: "",
        api_key: None,
        litellm_params: Some(&params),
    });
    assert_eq!(headers.get("Authorization").unwrap(), "Bearer eden-key");
    let base = config.get_complete_url("", None, &params).unwrap();
    let context = remix::VideoRequestContext {
        api_base: &base,
        litellm_params: &params,
        headers: &headers,
    };
    let (url, body) = config
        .transform_video_remix_request("video_lake", "fog", None, context)
        .unwrap();
    assert_eq!(url, "https://eden.test/v3/videos/video_lake/remix");
    assert_eq!(body.get("prompt"), Some(&Json::Text("fog".to_owned())));
}

#[derive(Clone, Copy)]
enum EdenRead {
    Status,
    List,
    Content,
    Remix,
}

impl EdenRead {
    fn path(self) -> String {
        let id = encode_video_id_with_provider("video_lake", "edenai", None);
        match self {
            Self::Status => format!("/v1/videos/{id}"),
            Self::List => "/v1/videos?custom_llm_provider=edenai&limit=2".to_owned(),
            Self::Content => format!("/v1/videos/{id}/content"),
            Self::Remix => format!("/v1/videos/{id}/remix"),
        }
    }

    fn upstream(self) -> &'static str {
        match self {
            Self::Status => "/v3/videos/video_lake",
            Self::List => "/v3/videos",
            Self::Content => "/v3/videos/video_lake/content",
            Self::Remix => "/v3/videos/video_lake/remix",
        }
    }

    fn response(self) -> (&'static str, &'static str) {
        match self {
            Self::Status => (
                "application/json",
                r#"{"id":"video_lake","object":"video","status":"completed","cost":0.125}"#,
            ),
            Self::List => (
                "application/json",
                r#"{"object":"list","data":[{"id":"video_lake","object":"video","status":"completed"}],"has_more":false}"#,
            ),
            Self::Content => ("video/mp4", "eden-video-bytes"),
            Self::Remix => (
                "application/json",
                r#"{"id":"video_lake","object":"video","status":"queued"}"#,
            ),
        }
    }
}

#[rstest]
#[case::status(EdenRead::Status, false)]
#[case::missing_status(EdenRead::Status, true)]
#[case::list(EdenRead::List, false)]
#[case::missing_list(EdenRead::List, true)]
#[case::content(EdenRead::Content, false)]
#[case::missing_content(EdenRead::Content, true)]
#[case::remix(EdenRead::Remix, false)]
#[tokio::test]
async fn eden_video_routes(#[case] read: EdenRead, #[case] missing: bool) {
    let response = eden_video_exchange(read, missing).await;
    if missing {
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        return;
    }
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    match read {
        EdenRead::Status => {
            let json: JsonValue = serde_json::from_slice(&body).unwrap();
            let id = encode_video_id_with_provider("video_lake", "edenai", None);
            assert_eq!(
                json.get("id").and_then(JsonValue::as_str),
                Some(id.as_str())
            );
            let cost: JsonValue = serde_json::from_str("0.125").unwrap();
            assert_eq!(
                json.pointer("/usage/provider_reported_cost_usd"),
                Some(&cost)
            );
        }
        EdenRead::List => {
            let page: JsonValue = serde_json::from_slice(&body).unwrap();
            let id = encode_video_id_with_provider("video_lake", "edenai", None);
            assert_eq!(
                page.pointer("/data/0/id").and_then(JsonValue::as_str),
                Some(id.as_str())
            );
        }
        EdenRead::Content => assert_eq!(body.as_ref(), b"eden-video-bytes"),
        EdenRead::Remix => {
            let json: JsonValue = serde_json::from_slice(&body).unwrap();
            assert_eq!(
                json.get("status").and_then(JsonValue::as_str),
                Some("queued")
            );
        }
    }
}

#[rstest]
#[case::list(EdenRead::List)]
#[case::remix(EdenRead::Remix)]
#[tokio::test]
async fn eden_video_requires_key(#[case] read: EdenRead) {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("general_settings: {master_key: sk-test}\nenvironment_variables: {EDENAI_API_BASE: 'http://127.0.0.1:1/v3'}")
    .unwrap();
    let app = eden_app(state_for(&config));
    let response = app.oneshot(eden_video_request(read)).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

async fn eden_video_exchange(read: EdenRead, missing: bool) -> Response {
    let (status, headers, body) = if missing {
        (
            "404 Not Found",
            [("content-type", "application/json")],
            r#"{"error":{"message":"video not found"}}"#,
        )
    } else {
        let (media, body) = read.response();
        ("200 OK", [("content-type", media)], body)
    };
    let upstream = serve(reply(status, &headers, body), Duration::ZERO).unwrap();
    let app = eden_video_router(&format!("http://{}/v3", upstream.address));
    let request = eden_video_request(read);
    let response = app.oneshot(request).await.unwrap();
    let sent = captured(upstream).await.unwrap();
    let target = sent.line.split_whitespace().nth(1).unwrap();
    assert_eq!(target.split('?').next().unwrap(), read.upstream());
    let sent_headers = sent.head.to_ascii_lowercase();
    assert!(sent_headers.contains("authorization: bearer eden-key\r\n"));
    response
}

fn eden_video_request(operation: EdenRead) -> Request<Body> {
    let (method, body) = if matches!(operation, EdenRead::Remix) {
        (Method::POST, Body::from(r#"{"prompt":"fog"}"#))
    } else {
        (Method::GET, Body::empty())
    };
    Request::builder()
        .method(method)
        .uri(operation.path())
        .header("authorization", "Bearer sk-test")
        .header("content-type", "application/json")
        .body(body)
        .unwrap()
}

#[test]
fn eden_video_json_preserves_openai_multipart() {
    let eden = eden_video_config();
    assert!(Creator::OpenAi(eden.openai.clone()).use_multipart_form_data());
    assert!(!Creator::Eden(eden).use_multipart_form_data());
}

fn eden_video_router(base: &str) -> Router {
    let source = format!(
        "general_settings: {{master_key: sk-test}}\nenvironment_variables: {{EDENAI_API_BASE: '{base}', EDENAI_API_KEY: eden-key}}\n"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .unwrap();
    eden_app(state_for(&config))
}

fn eden_app(state: Arc<ServerState>) -> Router {
    assert!(state.shared.router.install(video_router(&state.config)));
    router(state, Router::new(), Router::new())
}

#[rstest]
#[case::video(
    "/videos",
    "pruna/p-video",
    "input_reference",
    r#"{"file_id":"file_lake"}"#,
    StatusCode::OK
)]
#[case::image(
    "/images/generations",
    "openai/gpt-image-1-mini",
    "size",
    r#""1024x1024""#,
    StatusCode::OK
)]
#[case::image_error(
    "/images/generations",
    "openai/gpt-image-1-mini",
    "size",
    r#""1024x1024""#,
    StatusCode::NOT_FOUND
)]
#[case::image_embedded_error(
    "/images/generations",
    "openai/gpt-image-1-mini",
    "size",
    r#""1024x1024""#,
    StatusCode::TOO_MANY_REQUESTS
)]
#[case::image_embedded_error_without_code(
    "/images/generations",
    "openai/gpt-image-1-mini",
    "size",
    r#""1024x1024""#,
    StatusCode::BAD_REQUEST
)]
#[tokio::test]
async fn eden_media_generation(
    #[case] endpoint: &str,
    #[case] model: &str,
    #[case] option: &str,
    #[case] value: &str,
    #[case] expected: StatusCode,
) {
    let video = endpoint == "/videos";
    let provider_body = if video {
        r#"{"id":"video_lake","object":"video","status":"queued","cost":0}"#
    } else if expected == StatusCode::TOO_MANY_REQUESTS {
        r#"{"error":{"code":429,"message":"slow down"}}"#
    } else if expected == StatusCode::BAD_REQUEST {
        r#"{"error":{"message":"slow down"}}"#
    } else {
        r#"{"created":1,"data":[{"b64_json":"bGFrZQ=="}],"cost":0.125}"#
    };
    let status = if expected == StatusCode::NOT_FOUND {
        "404 Not Found"
    } else {
        "200 OK"
    };
    let headers = [("content-type", "application/json")];
    let server = serve(reply(status, &headers, provider_body), Duration::ZERO).unwrap();
    let app = eden_media_router(model, &format!("http://{}/v3", server.address));
    let body = format!(r#"{{"model":"media","prompt":"lake","{option}":{value}}}"#);
    let request = eden_post(&format!("/v1{endpoint}"), body);
    let response = app.oneshot(request).await.unwrap();
    let wire = captured(server).await.unwrap();
    assert_eden_generation_wire(&wire, endpoint, model, option, value);
    assert_eq!(response.status(), expected);
    if expected == StatusCode::OK {
        assert_eden_generation(response, video).await;
    }
}

fn assert_eden_generation_wire(
    wire: &Captured,
    endpoint: &str,
    model: &str,
    option: &str,
    value: &str,
) {
    assert!(wire.line.starts_with(&format!("POST /v3{endpoint} ")));
    assert!(
        wire.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-eden-test\r\n")
    );
    let sent: JsonValue = serde_json::from_str(&wire.body).unwrap();
    assert_eq!(sent.get("model").and_then(JsonValue::as_str), Some(model));
    let expected: JsonValue = serde_json::from_str(value).unwrap();
    assert_eq!(sent.get(option), Some(&expected));
}

fn eden_post(path: &str, body: String) -> Request<Body> {
    Request::post(path)
        .header("authorization", "Bearer sk-test")
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap()
}

fn eden_media_router(model: &str, base: &str) -> Router {
    let source = format!(
        "general_settings: {{master_key: sk-test}}\nenvironment_variables: {{EDENAI_API_BASE: '{base}', EDENAI_API_KEY: sk-eden-test}}\nmodel_list:\n  - model_name: media\n    litellm_params: {{model: edenai/{model}, api_key: sk-eden-test}}\n",
    );
    let pairs = [
        ("EDENAI_API_BASE", base),
        ("EDENAI_API_KEY", "sk-other-key"),
    ];
    let environment = pairs.map(|(key, value)| (key.to_owned(), value.to_owned()));
    let config = ConfigLoader {
        lookup: BTreeMap::from(environment.clone()),
    }
    .load(&source)
    .unwrap();
    eden_app(state_in(&config, BTreeMap::from(environment)))
}

async fn assert_eden_generation(response: Response, video: bool) {
    assert_eq!(response.status(), StatusCode::OK);
    let cost_header = response.headers().get("x-litellm-response-cost").cloned();
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let body: JsonValue = serde_json::from_slice(&bytes).unwrap();
    if video {
        assert_eq!(
            body.pointer("/usage/provider_reported_cost_usd")
                .and_then(JsonValue::as_u64),
            Some(0)
        );
    } else {
        assert_eq!(
            cost_header.as_ref().and_then(|value| value.to_str().ok()),
            Some("0.125")
        );
        assert_eq!(
            body.pointer("/data/0/b64_json").and_then(JsonValue::as_str),
            Some("bGFrZQ==")
        );
    }
}

#[rstest]
#[case::chat("/v1/chat/completions", r#"{"model":"media","messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":true}}"#, "/choices/0/delta/content", Some("0.125"))]
#[case::text(
    "/v1/completions",
    r#"{"model":"media","prompt":"hi","stream":true}"#,
    "/choices/0/text",
    None
)]
#[tokio::test]
async fn eden_chat_stream_cost(
    #[case] path: &str,
    #[case] sent: &str,
    #[case] text: &str,
    #[case] cost: Option<&str>,
) {
    let answer = reply(
        "200 OK",
        &[("content-type", "text/event-stream")],
        "data: {\"id\":\"usage-eden\",\"object\":\"chat.completion.chunk\",\"created\":1700000000,\"model\":\"openai/gpt-4o-mini\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hello\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1,\"total_tokens\":2},\"cost\":0.125,\"x-edenai-cost\":\"0.25\"}\n\ndata: [DONE]\n\n",
    );
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let base = format!("http://{}/v3", upstream.address);
    let app = eden_media_router("openai/gpt-4o-mini", &base);
    let response = app.oneshot(eden_post(path, sent.to_owned())).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let frames: Vec<JsonValue> = SseParser::default()
        .push(&body)
        .unwrap()
        .into_iter()
        .filter_map(|frame| serde_json::from_slice(&frame).ok())
        .collect();
    assert!(
        frames
            .iter()
            .any(|frame| frame.pointer(text).and_then(JsonValue::as_str) == Some("hello"))
    );
    let usage = frames
        .iter()
        .find_map(|frame| frame.pointer("/usage/cost").cloned());
    if let Some(expected) = cost {
        assert_eq!(usage, Some(serde_json::from_str(expected).unwrap()));
    }
    captured(upstream).await.unwrap();
}

mod media_providers;
