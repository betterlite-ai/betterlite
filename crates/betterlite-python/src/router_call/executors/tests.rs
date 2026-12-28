#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::video_router_calls::types::{VideoCallArgs, VideoReply};
use betterlite_error::error::details::ResponseDetails;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_sdk::router_call_contract::executors::GenericExecutors;
use betterlite_sdk::router_generic::ANTHROPIC_MESSAGES;
use rstest::rstest;
use std::fs;
use std::time::Duration;
use tempfile::NamedTempFile;

use super::{generic_executors, video_entries};
use crate::completion::setup::outbound_client;
use crate::messages::session::MessagesCore;
use crate::responses::tool_calls::NativeToolCalls;
use crate::router_call::assembly::{AssemblyInput, assemble};
use crate::router_call::convert::{NativeErrorPayload, generic_request};
use crate::router_call::settings::parse_with_environment;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_video_identifiers::ids::encode_video_id_with_provider;
use betterlite_router_ports::router_caches::RouterCaches;
use betterlite_router_ports::router_caches::scheduler::request_scheduler;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_types::ports::Executor;
use betterlite_sdk::router_container::stack::SessionClock;
use betterlite_sdk::router_video::executor::{VideoEntry, video_executors};
use tokio::runtime::Handle;

#[rstest]
fn video_names_follow_messages_once_each() {
    let client = outbound_client(&BTreeMap::new()).unwrap();
    let entries = generic_executors(&client).unwrap();
    let names = std::iter::once(ANTHROPIC_MESSAGES)
        .chain(entries.additional.iter().map(|(name, _)| name.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        [
            "anthropic_messages",
            "avideo_generation",
            "avideo_list",
            "avideo_status",
            "avideo_content",
            "avideo_remix",
            "avideo_create_character",
            "avideo_get_character",
            "avideo_edit",
            "avideo_extension",
        ]
    );
}

struct Refused;

#[async_trait]
impl VideoEntry for Refused {
    async fn call(&self, args: VideoCallArgs) -> Result<VideoReply, ErrorClass> {
        assert_eq!(args.fields["video_id"], "vid_1");
        let details = ResponseDetails::for_provider("bad video".to_owned(), None, "openai");
        Err(ErrorClass::BadRequest(Box::new(details)))
    }
}

#[rstest]
#[tokio::test]
async fn video_sdk_failure_keeps_class_and_message() {
    let client = outbound_client(&BTreeMap::new()).unwrap();
    let messages = MessagesCore::build("{}").unwrap();
    let mut entries = video_entries(&client, &messages).unwrap();
    entries.status = Arc::new(Refused);
    let registered = GenericExecutors::new(video_executors(entries)).unwrap();
    let request =
        generic_request(r#"{"call_type":"avideo_status","args":{"video_id":"vid_1"}}"#).unwrap();
    let executor = registered.executor(&request.call_type).unwrap();
    let Err(error) = executor.call(request).await else {
        panic!("the SDK refused this video")
    };
    let native = NativeErrorPayload::from_generic_error(&error);
    assert_eq!(native.kind, "BadRequestError");
    assert_eq!(native.status_code, Some(400));
    assert_eq!(native.message, "bad video");
    assert_eq!(native.llm_provider.as_deref(), Some("openai"));
}

fn ca_environment(setting: &str, file: &NamedTempFile) -> BTreeMap<String, String> {
    let ca = include_bytes!("../../../../betterlite-http/fuzz/corpus/http_policy/trusted-ca.pem");
    fs::write(file.path(), ca).unwrap();
    BTreeMap::from([
        (setting.to_owned(), file.path().to_str().unwrap().to_owned()),
        ("LITELLM_USER_AGENT".to_owned(), "router-video".to_owned()),
    ])
}

#[rstest]
#[case::page("200 OK", r#"{"data":[]}"#)]
#[case::error_page("400 Bad Request", r#"{"error":{"message":"denied"}}"#)]
#[tokio::test]
async fn video_list_preserves_routed_pages(#[case] status: &str, #[case] body: &str) {
    let response = video_get("avideo_list", status, body).await.unwrap();
    let VideoReply::Json(value) = response else {
        panic!("expected a video list page")
    };
    assert_eq!(value.get("data").is_some(), status == "200 OK");
    if status == "400 Bad Request" {
        assert_eq!(value["error"]["message"], "denied");
    }
    let hidden = &value["_hidden_params"];
    assert_eq!(hidden["model_id"], "east");
    assert_eq!(
        hidden["additional_headers"]["x-litellm-model-group"],
        "public"
    );
}

#[tokio::test]
async fn video_status_decodes_the_body_on_http_errors() {
    let response = video_get(
        "avideo_status",
        "400 Bad Request",
        r#"{"id":"vid-1","object":"video","status":"queued"}"#,
    )
    .await
    .unwrap();
    let VideoReply::Json(value) = response else {
        panic!("expected a video status object")
    };
    assert_eq!(value["status"], "queued");
    let class = video_get(
        "avideo_status",
        "400 Bad Request",
        r#"{"error":{"message":"denied"}}"#,
    )
    .await
    .unwrap_err();
    assert!(matches!(class, ErrorClass::InternalServer(_)));
}

async fn video_get(name: &str, status: &str, body: &str) -> Result<VideoReply, ErrorClass> {
    let client = outbound_client(&BTreeMap::new()).unwrap();
    let messages = MessagesCore::build("{}").unwrap();
    let entries = video_entries(&client, &messages).unwrap();
    let entry = if name == "avideo_status" {
        entries.status
    } else {
        entries.list
    };
    let server = serve(reply(status, &[], body), Duration::ZERO).unwrap();
    let args = VideoCallArgs {
        fields: serde_json::from_str(&format!(
            r#"{{"custom_llm_provider":"openai","video_id":"vid-1","api_key":"dep","api_base":"http://{}/v1","model_info":{{"id":"east"}},"litellm_metadata":{{"model_group":"public"}}}}"#,
            server.address
        )).unwrap(),
        uploads: Vec::new(),
        specific_deployment: false,
    };
    let result = entry.call(args).await;
    let captured = server.finish().unwrap();
    assert!(captured.line.starts_with("GET /v1/videos"));
    result
}

#[rstest]
#[case::content("SSL_VERIFY", "video")]
#[case::character(
    "SSL_CERT_FILE",
    r#"{"object":"character","id":"char_1","name":"hero","created_at":1}"#
)]
#[tokio::test]
async fn video_credentials_load_private_ca_at_setup(#[case] setting: &str, #[case] response: &str) {
    let file = NamedTempFile::new().unwrap();
    let mut messages = MessagesCore::build("{}").unwrap();
    messages.host.environment = ca_environment(setting, &file);
    let client = outbound_client(&messages.host.environment).unwrap();
    let entries = video_entries(&client, &messages).unwrap();
    file.close().unwrap();
    let invalid = video_entries(&client, &messages).unwrap();
    let (entry, missing) = if setting == "SSL_VERIFY" {
        (entries.content, invalid.content)
    } else {
        (entries.get_character, invalid.get_character)
    };
    let server = serve(reply("200 OK", &[], response), Duration::ZERO).unwrap();
    let args = VideoCallArgs {
        fields: serde_json::from_str(&format!(
            r#"{{"custom_llm_provider":"openai","video_id":"v","character_id":"char_1","api_base":"http://{}/v1"}}"#,
            server.address
        )).unwrap(),
        uploads: Vec::new(),
        specific_deployment: false,
    };
    let answer = entry.call(args.clone()).await.unwrap();
    match answer {
        VideoReply::Bytes(bytes) => assert_eq!(bytes, response.as_bytes()),
        VideoReply::Json(value) => assert_eq!(value["id"], "char_1"),
    }
    let request = server.finish().unwrap();
    assert!(request.head.contains("user-agent: router-video"));
    let error = missing.call(args).await.unwrap_err();
    assert!(class_message(&error).contains("SSL_CERT_FILE"));
}

fn assembled_video(name: &str, base: &str) -> Executor {
    let settings = format!(
        r#"{{"model_list":[{{"model_name":"public","litellm_params":{{"model":"openai/sora-2","api_base":"{base}"}}}}]}}"#
    );
    let config = parse_with_environment(&settings, BTreeMap::new()).unwrap();
    let input = AssemblyInput {
        caches: RouterCaches::new(&config.config, None, Arc::new(|| 0.0_f64)).unwrap(),
        scheduler: request_scheduler(&config.config, None, Arc::new(|| 0.0_f64)).unwrap(),
        client: outbound_client(&config.environment).unwrap(),
        config,
        clock: Arc::new(SessionClock::start()),
        runtime: Handle::current(),
        tool_calls: Arc::new(NativeToolCalls::new().unwrap()),
    };
    let router = assemble(input).unwrap();
    router
        .endpoints
        .entries
        .into_iter()
        .find(|(operation, _)| operation == name)
        .unwrap()
        .1
}

#[rstest]
#[case::count_limit(256, 1, None)]
#[case::too_many(257, 1, Some("256 header fields"))]
#[case::byte_limit(1, 0xFFFD, None)]
#[case::too_large(1, 0xFFFE, Some("64 KiB"))]
#[case::combined_bytes(2, 0x7FFE, Some("64 KiB"))]
#[tokio::test]
async fn video_router_bounds_extra_headers(
    #[case] count: usize,
    #[case] bytes: usize,
    #[case] reason: Option<&str>,
) {
    let mut request = generic_request(
        r#"{"call_type":"avideo_list","args":{"custom_llm_provider":"openai","mock_response":[]}}"#,
    )
    .unwrap();
    let executor = assembled_video(&request.call_type, "https://example.invalid/v1");
    let headers = (0..count)
        .map(|index| (format!("x{index:02}"), Json::Text("x".repeat(bytes))))
        .collect();
    request
        .args
        .insert("extra_headers".to_owned(), Json::Object(headers));
    let outcome = executor.call(request).await;
    if let Some(expected) = reason {
        let Err(error) = outcome else {
            panic!("accepted oversized video headers")
        };
        let details = NativeErrorPayload::from_generic_error(&error);
        assert_eq!(details.kind, "Exception");
        assert!(details.message.contains("extra_headers"));
        assert!(details.message.contains(expected));
    } else {
        assert!(
            matches!(outcome.unwrap(), GenericOutcome::Json(Json::List(items)) if items.is_empty())
        );
    }
}

#[tokio::test]
async fn video_router_upload_strips_the_bridge_marker() {
    let response = r#"{"id":"v1","object":"video","status":"queued","model":"sora-2"}"#;
    let server = serve(reply("200 OK", &[], response), Duration::ZERO).unwrap();
    let base = format!("http://{}/v1", server.address);
    let mut request = generic_request(
        r#"{"call_type":"avideo_generation","args":{
        "model":"sora-2","custom_llm_provider":"openai","prompt":"wave","api_key":"dep",
        "_file_encoding":"base64",
        "input_reference":{"filename":"frame.png","content_type":"image/png","data_base64":"YWJj"}
    }}"#,
    )
    .unwrap();
    let executor = assembled_video(&request.call_type, &base);
    request.args.insert("api_base".to_owned(), Json::Text(base));
    executor.call(request).await.unwrap();
    let sent = server.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/videos HTTP/1.1");
    assert!(sent.body.contains("frame.png"));
    assert!(sent.body.contains("abc"));
    assert!(!sent.body.contains("_file_encoding"));
}

#[tokio::test]
async fn video_list_wraps_items_and_cursors_on_http_errors() {
    let body = r#"{"data":[{"id":"v1","model":"first"},{"id":"v2","model":"last"}],
        "first_id":"start","last_id":"end","has_more":true}"#;
    let response = video_get("avideo_list", "400 Bad Request", body)
        .await
        .unwrap();
    let VideoReply::Json(page) = response else {
        panic!("expected a video list page")
    };
    let encoded = |id, model| encode_video_id_with_provider(id, "openai", Some(model));
    assert_eq!(page["data"][0]["id"], encoded("v1", "first"));
    assert_eq!(page["data"][1]["id"], encoded("v2", "last"));
    assert_eq!(page["first_id"], encoded("start", "first"));
    assert_eq!(page["last_id"], encoded("end", "last"));
    assert_eq!(page["has_more"], true);
    assert_eq!(page["_hidden_params"]["model_id"], "east");
}

#[tokio::test]
async fn video_router_validates_headers_before_decoding_files() {
    let request = generic_request(
        r#"{"call_type":"avideo_generation","args":{
        "extra_headers":{"x-test":3},"input_reference":{"data_base64":"!!!"}
    }}"#,
    )
    .unwrap();
    let executor = assembled_video(&request.call_type, "https://example.invalid/v1");
    let Err(error) = executor.call(request).await else {
        panic!("accepted a non-string header")
    };
    assert_eq!(
        error.to_string(),
        "the extra_headers argument is not a map of strings"
    );
}
