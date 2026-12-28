#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use super::Provider;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::resource_sdk_settings::Settings;
use betterlite_config::types::ProxyTrust;
use betterlite_core::api::video_character_transport::clients::CharacterClients as _;
use betterlite_core::api::video_character_transport::config::{
    CharacterConfig as _, CharacterEnvironment,
};
use betterlite_core::api::videos_http_transport::client::{ClientRequest, ClientSource as _};
use betterlite_http::client_kind::ClientKind;
use betterlite_http::interactions::base::Params;
use betterlite_http::interactions::base::RequestHeaders;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::controls::json_value::JsonValue as Parameter;
use betterlite_models::resolution::CatalogTables;
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::{DateTime, FixedOffset};
use rstest::rstest;
use secrecy::ExposeSecret as _;

use super::{
    ErrorClass, JsonValue, OBJECT, VideoOptions, VideoReply, class_message, plain_args, reply,
    serve,
};
use crate::call_wrapper::ports::{IdSource, WrapperClock};
use crate::router_container::stack::{SessionClock, SessionIds};
use crate::router_video::client::VideoClient;
use crate::router_video::client::pool::Pool;

fn clients(environment: &BTreeMap<String, String>) -> (ProxiedClient, Pool) {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), environment).unwrap();
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load("model_list: []")
    .unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let pool = Pool::new(&config, environment, &client, None).unwrap();
    (client, pool)
}

pub(super) fn provider_client() -> VideoClient {
    let snapshot = CatalogSnapshot::from(BundledCatalog::default().get());
    VideoClient {
        pool: clients(&BTreeMap::new()).1,
        catalog: CatalogTables::new(Arc::new(CatalogStore::from(Arc::new(snapshot)))),
        redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
        settings: Settings::default(),
        clock: Box::new(SessionClock::start()),
        ids: Box::new(SessionIds),
        timeout_seconds: 30.0,
        python_router: false,
        drop_params: false,
    }
}

#[rstest]
#[case::configured("true", None, true)]
#[case::verified("true", Some(true), true)]
#[case::explicit_override("true", Some(false), false)]
#[case::enable_verification("false", Some(true), false)]
#[case::disabled("false", Some(false), true)]
fn executor_calls_share_the_router_pool(
    #[case] global: &str,
    #[case] ssl_verify: Option<bool>,
    #[case] shared: bool,
) {
    let (base, pool) = clients(&BTreeMap::from([(
        "SSL_VERIFY".to_owned(),
        global.to_owned(),
    )]));
    let value = ssl_verify.map(JsonValue::Bool);
    let source = &pool.select(value.as_ref());
    let client = source
        .client(ClientRequest {
            kind: ClientKind::Asynchronous,
            ssl_verify,
            custom_llm_provider: "openai",
        })
        .unwrap();
    assert_eq!(Arc::ptr_eq(&client.deployments, &base.deployments), shared);
    assert!(Arc::ptr_eq(&client.policy, &base.policy));
    assert!(Arc::ptr_eq(
        &client.deployments,
        &pool
            .select(value.as_ref())
            .clients
            .unwrap()
            .http
            .deployments
    ));
    let mut characters = source;
    let Err(failure) = characters.select_sync(&Params::new(), None) else {
        panic!("unexpected blocking client")
    };
    assert!(failure.to_string().contains("async client"));
}

#[rstest]
#[case::status(false)]
#[case::character(true)]
#[tokio::test]
async fn executor_calls_override_disabled_tls(#[case] character: bool) {
    let mut sdk = provider_client();
    sdk.pool = clients(&BTreeMap::from([
        ("SSL_VERIFY".to_owned(), "false".to_owned()),
        (
            "SSL_CERT_FILE".to_owned(),
            "missing-video-ca.pem".to_owned(),
        ),
    ]))
    .1;
    sdk.pool.select(None).clients.unwrap();
    sdk.pool
        .select(Some(&JsonValue::Bool(false)))
        .clients
        .unwrap();
    let entries = sdk.entries();
    let entry = if character {
        entries.get_character
    } else {
        entries.status
    };
    let mut args = plain_args(&[
        ("video_id", "video_1"),
        ("character_id", "char_1"),
        ("custom_llm_provider", "openai"),
        ("api_base", "http://127.0.0.1:1"),
    ]);
    args.fields
        .insert("ssl_verify".to_owned(), JsonValue::Bool(true));
    let failure = entry.call(args).await.unwrap_err();
    assert!(class_message(&failure).contains("SSL_CERT_FILE"));
}

#[derive(Default)]
struct LogSources {
    ids: AtomicUsize,
    clock: AtomicUsize,
}

#[rstest]
#[case::page(true, r#"{"error":{"message":"denied"}}"#, Some("denied"))]
#[case::sdk_error(false, r#"{"error":{"message":"denied"}}"#, None)]
#[case::invalid_body(true, "missing video", None)]
#[tokio::test]
async fn executor_calls_list_http_errors(
    #[case] decode: bool,
    #[case] body: &str,
    #[case] message: Option<&str>,
) {
    let server = serve(reply("404 Not Found", &[], body), Duration::ZERO).unwrap();
    let mut sdk = provider_client();
    sdk.python_router = decode;
    let mut args = plain_args(&[
        ("custom_llm_provider", "openai"),
        ("api_base", &format!("http://{}/v1", server.address)),
        ("api_key", "key"),
    ]);
    args.fields.extend(
        serde_json::from_str::<VideoOptions>(
            r#"{"model_info":{"id":"east"},"metadata":{"model_group":"public"}}"#,
        )
        .unwrap(),
    );
    let result = sdk.entries().list.call(args).await;
    assert_eq!(server.finish().unwrap().line, "GET /v1/videos HTTP/1.1");
    if let Some(expected) = message {
        let VideoReply::Json(value) = result.unwrap() else {
            panic!("expected an error page")
        };
        assert_eq!(value["error"]["message"], expected);
        assert!(value.get("data").is_none());
        let hidden = &value["_hidden_params"];
        assert_eq!(hidden["model_id"], "east");
        assert_eq!(
            hidden["additional_headers"]["x-litellm-model-group"],
            "public"
        );
    } else if decode {
        assert!(matches!(result, Err(ErrorClass::InternalServer(_))));
    } else {
        assert!(matches!(result, Err(ErrorClass::NotFound(_))));
    }
}

impl WrapperClock for Arc<LogSources> {
    fn now(&self) -> DateTime<FixedOffset> {
        self.clock.fetch_add(1, Ordering::Relaxed);
        DateTime::parse_from_rfc3339("2023-01-01T00:00:00Z").unwrap()
    }
    fn monotonic(&self) -> Duration {
        Duration::ZERO
    }
}
impl IdSource for Arc<LogSources> {
    fn next_call_id(&self) -> String {
        self.ids.fetch_add(1, Ordering::Relaxed);
        "test-call".to_owned()
    }
}

#[tokio::test]
async fn executor_calls_use_injected_logging_sources() {
    let sources = Arc::new(LogSources::default());
    let mut sdk = provider_client();
    sdk.clock = Box::new(Arc::clone(&sources));
    sdk.ids = Box::new(Arc::clone(&sources));
    let args = plain_args(&[
        ("model", "openai/sora-2"),
        ("prompt", "rain"),
        ("mock_response", OBJECT),
    ]);
    sdk.entries().generation.call(args).await.unwrap();
    assert_eq!(sources.clock.load(Ordering::Relaxed), 2);
    assert!(sources.ids.load(Ordering::Relaxed) > 0);
}

#[tokio::test]
async fn executor_calls_list_rejects_malformed_error_pages() {
    let server = serve(
        reply("404 Not Found", &[], r#"{"data":false}"#),
        Duration::ZERO,
    )
    .unwrap();
    let mut sdk = provider_client();
    sdk.python_router = true;
    let args = plain_args(&[
        ("custom_llm_provider", "openai"),
        ("api_base", &format!("http://{}/v1", server.address)),
    ]);
    let result = sdk.entries().list.call(args).await;
    assert_eq!(server.finish().unwrap().line, "GET /v1/videos HTTP/1.1");
    assert!(matches!(result, Err(ErrorClass::InternalServer(_))));
}

#[rstest]
#[case::unusable_global(JsonValue::Bool(true))]
#[case::unknown_bundle(JsonValue::String("missing.pem".to_owned()))]
#[tokio::test]
async fn executor_calls_mock_status_before_tls(#[case] verify: JsonValue) {
    let mut sdk = provider_client();
    sdk.pool = clients(&BTreeMap::from([
        ("SSL_VERIFY".to_owned(), "false".to_owned()),
        (
            "SSL_CERT_FILE".to_owned(),
            "missing-video-ca.pem".to_owned(),
        ),
    ]))
    .1;
    let mut args = plain_args(&[("video_id", "video_1"), ("mock_response", OBJECT)]);
    args.fields.insert("ssl_verify".to_owned(), verify);
    let VideoReply::Json(video) = sdk.entries().status.call(args).await.unwrap() else {
        panic!("expected a mock status")
    };
    assert_eq!(video["id"], "video_1");
}

#[rstest]
#[case::configured(Some("configured"), "Bearer configured")]
#[case::absent(None, "Bearer None")]
fn executor_calls_character_deployment_key(#[case] key: Option<&str>, #[case] expected: &str) {
    let sdk = provider_client();
    let provider = Provider {
        sdk: &sdk,
        clients: &sdk.pool.select(None),
        upload: None,
    };
    let mut params = Params::new();
    if let Some(text) = key {
        params.insert("api_key".to_owned(), Parameter::Text(text.to_owned()));
    }
    let headers = provider.validate_environment(CharacterEnvironment {
        api_key: None,
        headers: RequestHeaders::new(),
        model: "sora-2",
        litellm_params: &params,
    });
    assert_eq!(headers["Authorization"].expose_secret(), expected);
}
