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
use betterlite_core::api::video_router_calls::types::{VideoCallArgs, VideoCallKind, VideoReply};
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
use super::{
    bind, caller, deployments::DeploymentCalls, openai::Failure, sdk::NoBlockingClient, services,
};
use crate::app::inference::pre_call::pre_call_step;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::PreCallInput;
use crate::proxy_router::router::ProxyRouter;
use crate::routes::tests::state_for;
use crate::state::ServerState;

fn configured(name: &str) -> Arc<ServerState> {
    let source = format!(
        "model_list:\n  - model_name: '{name}'\n    litellm_params: {{model: openai/sora-2, api_key: deployed, api_base: https://deployment.test, timeout: 120}}\n    model_info: {{id: fixed}}\n"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .unwrap();
    let state = state_for(&config);
    let mut parts = RouterParts::from_config(&config, false, RouterConstruction::default());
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
    state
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
    let _routes = services(&state);
    let reads = recorder.0.lock().unwrap();
    assert!(reads.is_empty(), "services read secrets: {reads:?}");
}

async fn job(name: &str) -> VideoContentRequest {
    let server = configured(name);
    let identity = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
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
        key: &identity,
        route_type: RouteType::VideoContent,
        model: None,
        version: None,
        skip_guardrails: false,
    };
    let output = pre_call_step(&server).pre_call(input).await.unwrap();
    bind(
        &server,
        &caller(&server).unwrap(),
        server.shared.router.get(),
        output,
        &identity,
    )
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

#[tokio::test]
async fn deployment_team_boundary() {
    let calls = job("cinema").await.router.unwrap();
    let selected = calls.avideo_content("openai/sora-2", args(true)).await;
    assert!(matches!(selected, Err(VideoRouterError::NotFound(_))));
    let by_id = calls.avideo_remix("fixed", args(false)).await;
    assert!(matches!(by_id, Err(VideoRouterError::NotFound(_))));
}

#[tokio::test]
async fn null_base_selects_default() {
    let server = configured("cinema");
    let runtime = caller(&server).unwrap();
    let calls = DeploymentCalls {
        router: server.shared.router.get().unwrap(),
        direct: job("cinema").await.direct,
        team: Some("studio".to_owned()),
    };
    let mut request = args(false);
    request.fields = serde_json::from_str(
        r#"{"model":"public","custom_llm_provider":"other","api_key":"sk-client","api_base":null,"timeout":5}"#,
    ).unwrap();
    let fields = calls
        .fields(VideoCallKind::Remix, "public", request)
        .unwrap();
    assert_eq!(fields.get("model").unwrap(), "openai/sora-2");
    assert_eq!(fields.get("custom_llm_provider").unwrap(), "openai");
    assert_eq!(fields.get("timeout").unwrap(), &JsonValue::from(5_u64));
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
async fn logging_taken_after_decode() {
    let direct = job("cinema").await.direct;
    let mut fields = VideoOptions::new();
    fields.insert("video_id".to_owned(), JsonValue::from("video_123"));
    fields.insert("custom_llm_provider".to_owned(), JsonValue::from("unknown"));
    let malformed = direct.remix(fields.clone()).await.unwrap_err();
    assert!(malformed.to_string().contains("prompt"));
    let unsupported = direct.content(fields.clone()).await.unwrap_err();
    assert!(unsupported.to_string().contains("unknown"));
    fields.insert("prompt".to_owned(), JsonValue::from("change"));
    let duplicate = direct.remix(fields).await.unwrap_err();
    assert!(duplicate.to_string().contains("already dispatched"));
}

#[tokio::test]
async fn unsupported_router_operations() {
    let calls = job("cinema").await.router.unwrap();
    let check = |result: Result<VideoReply, VideoRouterError>| {
        assert!(matches!(result, Err(VideoRouterError::NotFound(_))));
    };
    check(calls.avideo_generation("m", args(false)).await);
    check(calls.avideo_list("m", args(false)).await);
    check(calls.avideo_status("m", args(false)).await);
    check(calls.avideo_create_character("m", args(false)).await);
    check(calls.avideo_get_character("m", args(false)).await);
    check(calls.avideo_edit("m", args(false)).await);
    check(calls.avideo_extension("m", args(false)).await);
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
async fn unsupported_transforms() {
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
    provider
        .transform_video_create_request("m", "text", &params, video_context)
        .unwrap_err();
    provider
        .transform_video_list_request(remix::VideoListQuery::default(), list_context)
        .unwrap_err();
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

mod media_providers {
    use super::super::openai::AuthorizationError;
    use super::{
        Creator, Creators, Failure, HeaderMap, Headers, HttpReply, Json, Params, UpstreamResponse,
        VideoConfigTag, VideoEnvironment, VideoLogging, VideoRequestContext, configured, hosted,
    };
    use betterlite_core::api::video_generation_call::providers::VideoGenerationProviders as _;
    use betterlite_core::api::videos_http_transport::video_config::VideoHttpConfig as _;
    use rstest::rstest;

    #[tokio::test]
    async fn missing_credentials() {
        let Creator::Hosted(host) = hosted(&configured("cinema")) else {
            panic!("expected hosted")
        };
        let params = Params::new();
        let creators = Creators::for_call(host, 0, &params);
        assert!(matches!(
            creators.fal.get_complete_url("demo", None, &params),
            Err(Failure::Queue(AuthorizationError::Fal(_)))
        ));
        assert!(matches!(
            creators.runway.get_complete_url("demo", None, &params),
            Err(Failure::Queue(AuthorizationError::Runway(_)))
        ));
    }

    #[rstest]
    #[case::fal(
        VideoConfigTag::FalAi,
        "Key private",
        ("https://queue.fal.run", "fal-ai/demo", "/fal-ai/demo/requests/abc"),
        "prompt",
        br#"{"request_id":"abc"}"#
    )]
    #[case::runway(
        VideoConfigTag::RunwayMl,
        "Bearer private",
        ("https://api.dev.runwayml.com/v1", "text_to_video", "/tasks/abc"),
        "promptText",
        br#"{"id":"abc","status":"PENDING"}"#
    )]
    #[tokio::test]
    async fn queued_job(
        #[case] tag: VideoConfigTag,
        #[case] key: &str,
        #[case] urls: (&str, &str, &str),
        #[case] field: &str,
        #[case] body: &[u8],
    ) {
        let (base, endpoint, content) = urls;
        let Creator::Hosted(host) = hosted(&configured("cinema")) else {
            panic!("expected hosted")
        };
        let params = Params::from([("api_key".to_owned(), Json::Text("private".to_owned()))]);
        let creators = Creators::for_call(host, 123, &params);
        let (provider, _source) = creators.video_config(&tag).unwrap();
        assert!(!provider.use_multipart_form_data());
        let model = "fal-ai/demo";
        let url = provider.get_complete_url(model, None, &params).unwrap();
        assert_eq!(url, base);
        let headers = provider.validate_environment(VideoEnvironment {
            headers: &Headers::new(),
            model,
            api_key: None,
            litellm_params: Some(&params),
        });
        assert_eq!(headers.get("Authorization").unwrap(), key);
        let context = VideoRequestContext {
            api_base: &url,
            litellm_params: &params,
            headers: &headers,
        };
        let (data, files, destination) = provider
            .transform_video_create_request(model, "river", &Params::new(), context)
            .unwrap();
        assert!(files.is_empty());
        assert_eq!(destination, format!("{base}/{endpoint}"));
        assert_eq!(data.get(field), Some(&Json::Text("river".to_owned())));
        let id = created_id(provider, model, body, &data);
        let (download, query) = provider
            .transform_video_content_request(&id, None, context)
            .unwrap();
        assert_eq!(download, format!("{base}{content}"));
        assert!(query.is_empty());
    }

    fn created_id(provider: &Creator, model: &str, body: &[u8], data: &Params) -> String {
        let raw = UpstreamResponse {
            status: 200,
            headers: HeaderMap::new(),
            body: body.to_vec(),
        };
        let reply = HttpReply {
            raw_response: &raw,
            logging_obj: &mut VideoLogging::default(),
            custom_llm_provider: None,
        };
        let video = provider
            .transform_video_create_response(model, reply, Some(data))
            .unwrap();
        assert_eq!(video.status, "queued");
        video.id
    }

    use super::{JsonValue, VideoCallArgs, args, job};
    use betterlite_core::api::video_generation_call::VideoGenerationRequest;
    use betterlite_core::api::video_generation_call::options::requested_optional_params;
    use betterlite_core::api::video_generation_call::providers::VideoGenerationConfig as _;
    use betterlite_core::operation::video_generation::Job;
    use betterlite_http_fixture::reply::reply;
    use betterlite_http_fixture::server::{serve, serve_each};
    use betterlite_openai::openai_video_identifiers::ids::encode_video_id_with_provider;
    use std::time::Duration;

    fn task(provider: &str, base: &str) -> VideoCallArgs {
        let mut call = args(false);
        let id = encode_video_id_with_provider("a", provider, Some("fal-ai/demo"));
        call.fields
            .insert("api_base".to_owned(), JsonValue::from(base));
        call.fields
            .insert("api_key".to_owned(), JsonValue::from("job-secret"));
        call.fields
            .insert("video_id".to_owned(), JsonValue::from(id));
        call.fields
            .insert("custom_llm_provider".to_owned(), JsonValue::from(provider));
        call
    }

    #[rstest]
    #[case::fal("fal_ai", "/fal-ai/demo/requests/a", "Key job-secret")]
    #[case::runway("runwayml", "/tasks/a", "Bearer job-secret")]
    #[tokio::test]
    async fn artifact_credentials(#[case] provider: &str, #[case] path: &str, #[case] auth: &str) {
        let artifact = serve(reply("200 OK", &[], "mp4"), Duration::ZERO).unwrap();
        let url = format!("http://{}/movie", artifact.address);
        let body =
            format!(r#"{{"status":"SUCCEEDED","output":["{url}"],"video":{{"url":"{url}"}}}}"#);
        let queue = serve(
            reply("200 OK", &[("content-type", "application/json")], &body),
            Duration::ZERO,
        )
        .unwrap();
        let call = task(provider, &format!("http://{}", queue.address));
        let bytes = job("cinema")
            .await
            .direct
            .content(call.fields)
            .await
            .unwrap();
        assert_eq!(bytes, b"mp4");
        let sent = queue.finish().unwrap();
        assert_eq!(sent.line, format!("GET {path} HTTP/1.1"));
        assert!(sent.head.contains(auth));
        let fetch = artifact.finish().unwrap();
        assert_eq!(fetch.line, "GET /movie HTTP/1.1");
        assert!(!fetch.head.to_ascii_lowercase().contains("authorization"));
        assert!(!fetch.head.contains("job-secret"));
        assert!(!fetch.head.to_ascii_lowercase().contains("x-runway-version"));
    }

    #[tokio::test]
    async fn fal_completed_probe() {
        let queue = serve_each(vec![
            reply("200 OK", &[], r#"{"status":"COMPLETED","request_id":"a"}"#),
            reply(
                "200 OK",
                &[],
                r#"{"video":{"url":"https://artifacts.example/movie"}}"#,
            ),
        ])
        .unwrap();
        let call = task("fal_ai", &format!("http://{}", queue.address));
        let result = job("cinema")
            .await
            .direct
            .call(Job::Status, call)
            .await
            .unwrap();
        assert_eq!(
            result.get("status").and_then(JsonValue::as_str),
            Some("completed")
        );
        let requests = queue.finish().unwrap();
        let [status, probe] = requests.as_slice() else {
            panic!("expected two requests")
        };
        assert_eq!(status.line, "GET /fal-ai/demo/requests/a/status HTTP/1.1");
        assert_eq!(probe.line, "GET /fal-ai/demo/requests/a HTTP/1.1");
        assert!(status.head.contains("Key job-secret"));
        assert!(probe.head.contains("Key job-secret"));
    }

    #[tokio::test]
    async fn runway_create() {
        let queue = serve(
            reply("200 OK", &[], r#"{"id":"job","status":"PENDING"}"#),
            Duration::ZERO,
        )
        .unwrap();
        let mut call = task("runwayml", &format!("http://{}", queue.address));
        call.fields.remove("video_id");
        call.fields
            .insert("model".to_owned(), JsonValue::from("runwayml/gen4_turbo"));
        call.fields
            .insert("prompt".to_owned(), JsonValue::from("flight"));
        call.fields.insert(
            "input_reference".to_owned(),
            JsonValue::from("https://example.test/plane"),
        );
        let result = job("cinema")
            .await
            .direct
            .call(Job::Generation, call)
            .await
            .unwrap();
        assert_eq!(
            result.get("status").and_then(JsonValue::as_str),
            Some("queued")
        );
        let sent = queue.finish().unwrap();
        assert_eq!(sent.line, "POST /image_to_video HTTP/1.1");
        assert!(sent.head.contains("Bearer job-secret"));
        assert!(sent.head.contains("x-runway-version: 2024-11-06"));
        assert!(sent.body.contains("promptImage"));
        assert!(!sent.body.contains("job-secret"));
    }

    #[tokio::test]
    async fn hosted_map_omits_reference() {
        let creator = hosted(&configured("cinema"));
        assert!(creator.use_multipart_form_data());
        let mut call = VideoGenerationRequest::new("sun".to_owned());
        call.kwargs.insert(
            "input_reference".to_owned(),
            Json::Text("https://example.test".to_owned()),
        );
        let options = requested_optional_params(&mut call).unwrap();
        let mapped = creator.map_openai_params(&options.video, "omni", false);
        assert!(!mapped.contains_key("input_reference"));
        let raw = UpstreamResponse {
            status: 200,
            headers: HeaderMap::new(),
            body: b"video".to_vec(),
        };
        assert_eq!(
            creator
                .transform_video_content_response(&raw, &mut VideoLogging::default())
                .unwrap(),
            b"video"
        );
    }
    use super::VideoRouterError;
    use betterlite_core::api::video_router_calls::types::VideoUpload;
    use betterlite_error::error::ErrorClass;

    #[rstest]
    #[case::fal("fal_ai", "fal_ai/fal-ai/demo")]
    #[case::runway("runwayml", "runwayml/gen4_turbo")]
    #[tokio::test]
    async fn queued_upload(#[case] provider: &str, #[case] model: &str) {
        let mut call = task(provider, "http://127.0.0.1:9");
        call.fields.remove("video_id");
        call.fields
            .insert("model".to_owned(), JsonValue::from(model));
        call.fields
            .insert("prompt".to_owned(), JsonValue::from("a bird"));
        call.uploads.push(VideoUpload {
            field: "input_reference".to_owned(),
            filename: "bird.png".to_owned(),
            content_type: Some("image/png".to_owned()),
            bytes: b"image".to_vec(),
        });
        let Err(VideoRouterError::Mapped { class, message }) =
            job("cinema").await.direct.call(Job::Generation, call).await
        else {
            panic!("expected invalid reference")
        };
        assert_eq!(class.metadata().status_code, 400);
        assert!(matches!(class, ErrorClass::BadRequest(_)));
        assert!(message.contains("input_reference"));
    }

    #[rstest]
    #[case::fal("fal_ai", "failed")]
    #[case::runway("runwayml", "queued")]
    #[tokio::test]
    async fn status_error_body(#[case] provider: &str, #[case] expected: &str) {
        let queue = serve_each(vec![
            reply("404 Not Found", &[], r#"{"detail":"missing"}"#),
            reply("502 Bad Gateway", &[], "not JSON"),
        ])
        .unwrap();
        let base = format!("http://{}", queue.address);
        let video = job("cinema")
            .await
            .direct
            .call(Job::Status, task(provider, &base))
            .await
            .unwrap();
        assert_eq!(video.get("status").unwrap(), expected);
        if provider == "fal_ai" {
            assert_eq!(video.pointer("/error/code").unwrap(), "fal_error");
        } else {
            assert_eq!(video.get("id").unwrap(), "");
        }
        let Err(VideoRouterError::Mapped { class, .. }) = job("cinema")
            .await
            .direct
            .call(Job::Status, task(provider, &base))
            .await
        else {
            panic!("expected status decoding failure")
        };
        assert_eq!(class.metadata().status_code, 500);
        assert_eq!(queue.finish().unwrap().len(), 2);
    }

    #[rstest]
    #[case::fal_result("fal_ai", false, "404 Not Found", 404)]
    #[case::fal_artifact("fal_ai", true, "403 Forbidden", 403)]
    #[case::runway_artifact("runwayml", true, "404 Not Found", 404)]
    #[case::runway_denied("runwayml", true, "403 Forbidden", 403)]
    #[tokio::test]
    async fn content_failure(
        #[case] provider: &str,
        #[case] artifact: bool,
        #[case] status: &str,
        #[case] code: u16,
    ) {
        let failed = reply(
            status,
            &[("x-request-id", "failed-get")],
            r#"{"detail":"missing"}"#,
        );
        let origin = serve(failed, Duration::ZERO).unwrap();
        let url = format!("http://{}/movie", origin.address);
        let queue = artifact.then(|| {
            let body = format!(r#"{{"output":["{url}"],"video":{{"url":"{url}"}}}}"#);
            serve(reply("200 OK", &[], &body), Duration::ZERO).unwrap()
        });
        let address = queue
            .as_ref()
            .map_or(origin.address, |server| server.address);
        let call = task(provider, &format!("http://{address}"));
        let Err(VideoRouterError::MappedWithHeaders { class, headers, .. }) =
            job("cinema").await.direct.content(call.fields).await
        else {
            panic!("expected a mapped content error")
        };
        assert_eq!(headers.get("x-request-id").unwrap(), "failed-get");
        assert_eq!(class.metadata().status_code, code);
        if code == 404 {
            assert!(matches!(class, ErrorClass::NotFound(_)));
        } else if provider == "fal_ai" {
            assert!(matches!(class, ErrorClass::PermissionDenied(_)));
        } else {
            assert!(matches!(class, ErrorClass::Api(_)));
        }
        if let Some(server) = queue {
            assert!(server.finish().unwrap().line.starts_with("GET "));
        }
        assert!(origin.finish().unwrap().line.starts_with("GET "));
    }
    use axum::http::HeaderValue;
    use betterlite_core::api::fal::video_results::error::VideoResultsError;

    #[rstest]
    #[case::fal_result(VideoConfigTag::FalAi, false, 404)]
    #[case::fal_artifact(VideoConfigTag::FalAi, true, 403)]
    #[case::runway_artifact(VideoConfigTag::RunwayMl, true, 403)]
    #[tokio::test]
    async fn content_error_headers(
        #[case] tag: VideoConfigTag,
        #[case] artifact: bool,
        #[case] expected_status: u16,
    ) {
        let Creator::Hosted(host) = hosted(&configured("cinema")) else {
            panic!("expected hosted")
        };
        let creators = Creators::for_call(host, 0, &Params::new());
        let (provider, _source) = creators.video_config(&tag).unwrap();
        let origin = artifact.then(|| {
            let denied = reply("403 Forbidden", &[("x-request-id", "original")], "denied");
            serve(denied, Duration::ZERO).unwrap()
        });
        let raw = if let Some(server) = &origin {
            let url = format!("http://{}/movie", server.address);
            UpstreamResponse {
                status: 200,
                headers: HeaderMap::new(),
                body: format!(r#"{{"video":{{"url":"{url}"}},"output":["{url}"]}}"#).into_bytes(),
            }
        } else {
            let mut headers = HeaderMap::new();
            headers.insert("x-request-id", HeaderValue::from_static("original"));
            UpstreamResponse {
                status: 404,
                headers,
                body: br#"{"detail":"missing"}"#.to_vec(),
            }
        };
        let failure = provider
            .async_transform_video_content_response(&raw, &mut VideoLogging::default())
            .await
            .unwrap_err();
        let facts = provider.error_facts(&failure);
        assert_eq!(facts.status_code, Some(expected_status));
        assert_eq!(facts.headers.get("x-request-id").unwrap(), "original");
        if let Some(server) = origin {
            assert_eq!(server.finish().unwrap().line, "GET /movie HTTP/1.1");
        }
    }

    #[tokio::test]
    async fn artifact_timeout_status() {
        use std::collections::BTreeMap;

        use axum::body::Body;
        use axum::http::StatusCode;
        use axum::http::{Method, Request};
        use betterlite_config::loader::ConfigLoader;
        use betterlite_config::sections::deployment_construction::RouterConstruction;
        use betterlite_openai::openai_video_identifiers::ids::encode_video_id_with_provider;
        use betterlite_router_ports::proxy_router::parts::RouterParts;
        use tower::ServiceExt as _;

        use crate::proxy_router::router::ProxyRouter;
        use crate::routes::tests::{router, state_for};

        let artifact = serve_each(vec![
            reply("504 Gateway Timeout", &[], "Request timed out"),
            reply(
                "504 Gateway Timeout",
                &[("content-type", "text/plain; charset=utf-16le")],
                "R\0e\0q\0u\0e\0s\0t\0 \0t\0i\0m\0e\0d\0 \0o\0u\0t\0",
            ),
            reply("504 Gateway Timeout", &[], "upstream failure"),
        ])
        .unwrap();
        let url = format!("http://{}/movie", artifact.address);
        let body = format!(r#"{{"video":{{"url":"{url}"}}}}"#);
        let queue = serve_each(vec![
            reply("200 OK", &[], &body),
            reply("200 OK", &[], &body),
            reply("200 OK", &[], &body),
        ])
        .unwrap();
        let yaml = format!(
            "general_settings:\n  master_key: sk-master\nmodel_list:\n  - model_name: fal-ai/demo\n    litellm_params: {{model: fal_ai/fal-ai/demo, api_key: provider, api_base: 'http://{}', timeout: 120}}\n    model_info: {{id: media-0}}\n",
            queue.address
        );
        let config = ConfigLoader {
            lookup: BTreeMap::new(),
        }
        .load(&yaml)
        .unwrap();
        let state = state_for(&config);
        let parts = RouterParts::from_config(&config, false, RouterConstruction::default());
        assert!(
            state
                .shared
                .router
                .install(ProxyRouter::build(parts).unwrap())
        );
        let app = router(state, axum::Router::new(), axum::Router::new());
        let id = encode_video_id_with_provider("video_1", "fal_ai", Some("fal-ai/demo"));
        let uri = format!("/videos/{id}/content");
        let request = || {
            Request::builder()
                .method(Method::GET)
                .uri(uri.as_str())
                .header("authorization", "Bearer sk-master")
                .body(Body::empty())
                .unwrap()
        };
        let response = app.clone().oneshot(request()).await.unwrap();
        assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
        let response = app.clone().oneshot(request()).await.unwrap();
        assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
        let response = app.oneshot(request()).await.unwrap();
        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(artifact.finish().unwrap().len(), 3);
        assert_eq!(queue.finish().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn missing_content_url() {
        let Creator::Hosted(host) = hosted(&configured("cinema")) else {
            panic!("expected hosted")
        };
        let creators = Creators::for_call(host, 0, &Params::new());
        let raw = UpstreamResponse {
            status: 200,
            headers: HeaderMap::new(),
            body: b"{}".to_vec(),
        };
        let failure = creators
            .fal
            .async_transform_video_content_response(&raw, &mut VideoLogging::default())
            .await
            .unwrap_err();
        assert!(matches!(
            failure,
            Failure::Result(VideoResultsError::MissingVideoUrl)
        ));
        let missing = creators.fal.error_facts(&failure);
        assert_eq!(missing.status_code, None);
        assert!(missing.headers.is_empty());
    }
}
