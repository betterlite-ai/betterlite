#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use axum::body::Body;
use axum::http::{HeaderMap, Method, Request};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::ptu_pricing::PTU_COST_ATTRIBUTION_ENV_VAR;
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
use betterlite_core::api::videos_http_transport::video_config::{
    Headers, Params, VideoEnvironment, VideoHttpConfig, VideoLogging, VideoReply as HttpReply,
    VideoRequestContext,
};
use betterlite_core::operation::video_content::VideoContentRequest;
use betterlite_http::proxy::{
    UpstreamResponse, outbound::RequestBody, transport_error::TransportError,
};
use betterlite_models::decisions::Json;
use betterlite_openai::videos::VideoOptions;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_secret_managers::custom_interface::{
    CustomParams, CustomSecretError, CustomSecretFuture, CustomSecretManager,
};
use betterlite_secret_managers::secret_lookup::manager::ManagerState;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::settings::SecretManagerSettings;
use betterlite_secret_managers::secret_types::{KeyManagementSystem, SecretAccessMode};
use indexmap::IndexMap;
use secrecy::SecretString;
use serde_json::Number;

use super::creation::{Creator, Creators, HostedVllm};
use super::{caller, openai::Failure, sdk::NoBlockingClient, services};
use crate::api::video_content_remix_routes::tests::captured;
use crate::app::inference::video_runtime::VideoRuntime;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::PreCallInput;
use crate::proxy_router::router::ProxyRouter;
use crate::routes::tests::state_for;
use crate::state::ServerState;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use rstest::rstest;
use std::time::Duration;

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

#[derive(Default)]
struct FlagReads(Mutex<Vec<String>>);

impl CustomSecretManager for FlagReads {
    fn secret_manager_name(&self) -> &'static str {
        "flag-reads"
    }

    fn async_read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        optional_params: Option<&'borrowed CustomParams>,
    ) -> CustomSecretFuture<'borrowed, Option<SecretString>> {
        let result = self.sync_read_secret(secret_name, optional_params);
        Box::pin(async move { result })
    }

    fn sync_read_secret(
        &self,
        secret_name: &str,
        _optional_params: Option<&CustomParams>,
    ) -> Result<Option<SecretString>, CustomSecretError> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(secret_name.to_owned());
        Ok(match secret_name {
            PTU_COST_ATTRIBUTION_ENV_VAR => Some(SecretString::from("true")),
            _ => None,
        })
    }
}

#[test]
fn installed_router_reads_no_secrets() {
    let state = configured("cinema");
    let runtime = VideoRuntime::build(&state).unwrap().unwrap();
    let recorder = Arc::new(FlagReads::default());
    let manager = Arc::clone(&recorder);
    *state.shared.secrets.manager.write().unwrap() = Some(Arc::new(ManagerState {
        client: SecretManagerClient::Custom(manager),
        settings: Some(SecretManagerSettings::default()),
        system: Some(KeyManagementSystem::Custom),
        access_mode: SecretAccessMode::ReadOnly,
        hosted_keys: None,
        writer: None,
    }));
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

mod media_providers;
