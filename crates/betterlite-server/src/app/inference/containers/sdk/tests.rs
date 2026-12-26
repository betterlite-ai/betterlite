#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::PoisonError;
use std::time::Duration;

use crate::app::inference::containers::tests::provider;
use betterlite_config::loader::ConfigLoader;
use betterlite_core::api::container_file_endpoints::call::{
    ContainerFileCall, DEFAULT_PROVIDER, DEFAULT_TIMEOUT_SECONDS,
};
use betterlite_core::api::container_file_endpoints::handler::ContainerConfigLookup as _;
use betterlite_core::api::container_router_calls::types::{
    ContainerReply, ContainerRouteType, ContainerSdkError,
};
use betterlite_http::proxy::pool::PoolError;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::containers::container_file_http::ContainerFileUpload;
use betterlite_openai::containers::container_file_http::transport::ClientSource as _;
use betterlite_openai::containers::costs::ContainerCosts as _;
use betterlite_openai::openai_base_config::Object;
use betterlite_prompts::media_metadata::{FileBody, FileData};
use betterlite_sdk::router_container::sdk::ContainerSdk as _;
use betterlite_sdk::router_container::stack::{SessionIds, logging_state};
use indexmap::IndexMap;
use rstest::rstest;
use rust_decimal::Decimal;
use tokio::task::JoinSet;

use super::files::{direct_list, direct_upload, file_logging};
use super::{SessionPrice, Upstream};
use crate::routes::tests::{empty_config, state_for};

#[test]
fn cost_scales_with_sessions() {
    let price = SessionPrice(Decimal::new(3, 2));
    assert_eq!(price.code_interpreter_cost(2, "openai"), Decimal::new(6, 2));
}

#[test]
fn transport_uses_call_deadline() {
    let state = state_for(&empty_config());
    let upstream = Upstream::new(&state);
    let client = upstream.client(Some(Duration::from_secs(17))).unwrap();
    let pool = client.transport;
    assert_eq!(
        pool.async_client(None).unwrap().deadline,
        Duration::from_secs(17)
    );
    assert!(matches!(pool.blocking_client(None), Err(PoolError::Closed)));
    let fallback = upstream.pool(None).unwrap();
    assert_eq!(
        upstream.pool(Some(Duration::ZERO)).unwrap().deadline,
        fallback.deadline
    );
    assert!(!fallback.deadline.is_zero());
}

fn file_call() -> ContainerFileCall {
    let extra = IndexMap::from([("trace_id".to_owned(), Json::Text("trace-1".to_owned()))]);
    ContainerFileCall {
        container_id: Some("cntr_1".to_owned()),
        file_id: None,
        after: None,
        limit: None,
        order: None,
        file: None,
        timeout: Some(Duration::from_secs(DEFAULT_TIMEOUT_SECONDS)),
        api_key: None,
        api_base: None,
        api_version: None,
        custom_llm_provider: DEFAULT_PROVIDER.to_owned(),
        extra_headers: None,
        extra_query: None,
        extra_body: None,
        mock_response: Some(Json::Text(
            r#"{"object":"list","data":[],"has_more":false}"#.to_owned(),
        )),
        litellm_call_id: Some("file-call".to_owned()),
        extra,
    }
}

fn upload() -> ContainerFileUpload {
    let file_data = FileData::Tuple3 {
        filename: Some("a.txt".to_owned()),
        content: FileBody::Bytes(b"example".to_vec()),
        content_type: Some("text/plain".to_owned()),
    };
    ContainerFileUpload { file_data }
}

#[tokio::test]
async fn file_sdk_preserves_json() {
    let state = state_for(&empty_config());
    let upstream = Upstream::new(&state);
    let mut call = file_call();
    let list = upstream.list_files(call.clone()).await.unwrap();
    assert_eq!(list["object"], "list");
    let routed = upstream
        .file_call(ContainerRouteType::ListFiles.name(), call.clone())
        .await
        .unwrap();
    assert_eq!(routed, ContainerReply::Json(list));
    let file = r#"{"id":"cfile_1","object":"container.file","container_id":"cntr_1","bytes":12,"created_at":25,"path":"/a.txt","source":"user"}"#;
    call.mock_response = Some(serde_json::from_str(file).unwrap());
    let missing = upstream.upload_file(call.clone()).await;
    assert!(matches!(missing, Err(ContainerSdkError::Argument { key, .. }) if key == "file"));
    call.file = Some(upload());
    let uploaded = upstream.upload_file(call).await.unwrap();
    assert_eq!(uploaded["id"], "cfile_1");
}

#[test]
fn logging_preserves_correlation() {
    let state = state_for(&empty_config());
    let upstream = Upstream::new(&state);
    let route = ContainerRouteType::Create;
    let logging = upstream.logging(route, Some("call_1")).unwrap();
    let record = logging.into_inner().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(record.call_type, "create_container");
    assert_eq!(record.litellm_call_id, "call_1");
    let name = ContainerRouteType::ListFiles.name();
    let client = upstream.client(None).unwrap();
    let generated = logging_state(
        name,
        Some("call_2"),
        &client.redactor,
        &SessionIds,
        &client.clock,
    )
    .unwrap();
    let raw = generated
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    assert_eq!(raw.call_type, "alist_container_files");
    assert_eq!(raw.litellm_call_id, "call_2");
}

#[test]
fn rejects_negative_timeout() {
    let state = state_for(&empty_config());
    let upstream = Upstream::new(&state);
    let route = ContainerRouteType::List;
    let logging = upstream.logging(route, None).unwrap();
    let result = upstream.collection(&logging, Some(-1.0_f64));
    let Err(ContainerSdkError::Argument { key, expected }) = result else {
        panic!("invalid timeout must fail before dispatch");
    };
    assert_eq!(key, "timeout");
    assert_eq!(expected, "seconds");
}

#[rstest]
#[case::global("api_key: sk-global, openai_key: sk-openai", "Bearer sk-global")]
#[case::openai("openai_key: sk-openai", "Bearer sk-openai")]
#[case::environment("organization: org-test", "Bearer sk-env")]
fn configured_credentials(#[case] settings: &str, #[case] auth: &str) {
    let loader = ConfigLoader {
        lookup: BTreeMap::from([("OPENAI_API_KEY".to_owned(), "sk-env".to_owned())]),
    };
    let yaml = format!(
        "model_list: []\nlitellm_settings: {{api_base: 'https://mock.example/v1', {settings}}}\n"
    );
    let config = loader.load(&yaml).unwrap();
    let upstream = Upstream::new(&state_for(&config));
    let client = upstream.client(None).unwrap();
    let provider = client.configs.container_config(ProviderId::Openai).unwrap();
    let headers = provider.validate_environment(&BTreeMap::new(), None);
    assert_eq!(headers["Authorization"], auth);
    assert_eq!(
        provider.get_complete_url(None, &Object::new()).unwrap(),
        "https://mock.example/v1/containers"
    );
}

#[rstest]
#[case::list(
    ContainerRouteType::ListFiles,
    "list_container_files",
    "GET",
    r#"{"object":"list","data":[],"has_more":false}"#
)]
#[case::upload(ContainerRouteType::UploadFile,"upload_container_file","POST",r#"{"id":"cfile_1","object":"container.file","container_id":"cntr_1","bytes":12,"created_at":25,"path":"/a.txt","source":"user"}"#)]
#[tokio::test]
async fn explicit_file_logging(
    #[case] route: ContainerRouteType,
    #[case] expected: &str,
    #[case] method: &str,
    #[case] document: &str,
) {
    let (server, base) = provider(document);
    let upstream = Upstream::new(&state_for(&empty_config()));
    let mut call = file_call();
    call.mock_response = None;
    call.api_base = Some(base);
    let logging = file_logging(&upstream, route, &mut call).unwrap();
    if route == ContainerRouteType::UploadFile {
        call.file = Some(upload());
        let reply_file = direct_upload(&upstream, &call, &logging).await.unwrap();
        assert_eq!(reply_file["id"], "cfile_1");
    } else {
        call.limit = Some(7);
        let page = direct_list(&upstream, &call, &logging).await.unwrap();
        assert_eq!(page["object"], "list");
    }
    check_file_log(
        &logging.into_inner().unwrap_or_else(PoisonError::into_inner),
        expected,
    );
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || server.finish());
    let sent = tasks.join_next().await.unwrap().unwrap().unwrap();
    assert!(
        sent.line
            .starts_with(&format!("{method} /v1/containers/cntr_1/files"))
    );
    if route == ContainerRouteType::ListFiles {
        assert!(sent.line.contains("limit=7"));
    } else {
        assert!(sent.body.contains("example"));
    }
}

fn check_file_log(record: &LoggingState, expected: &str) {
    assert_eq!(record.call_type, expected);
    assert_eq!(
        record.litellm_params.get("litellm_call_id"),
        Some(&Json::Text("file-call".to_owned()))
    );
    assert_eq!(
        record.optional_params.get("container_id"),
        Some(&Json::Text("cntr_1".to_owned()))
    );
}
