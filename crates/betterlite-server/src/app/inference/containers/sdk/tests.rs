#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_core::api::container_file_endpoints::call::{
    ContainerFileCall, DEFAULT_PROVIDER, DEFAULT_TIMEOUT_SECONDS,
};
use betterlite_core::api::container_file_endpoints::handler::ContainerConfigLookup as _;
use betterlite_core::api::container_router_calls::types::{
    ContainerCallArgs, ContainerCallError, ContainerCalls as _, ContainerReply, ContainerRouteType,
    ContainerSdkError,
};
use betterlite_http::proxy::pool::PoolError;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::containers::container_file_http::ContainerFileUpload;
use betterlite_openai::containers::container_file_http::transport::ClientSource as _;
use betterlite_openai::containers::costs::ContainerCosts as _;
use betterlite_openai::openai_base_config::Object;
use betterlite_prompts::media_metadata::{FileBody, FileData};
use betterlite_sdk::router_container::DirectContainer;
use betterlite_sdk::router_container::sdk::ContainerSdk as _;
use betterlite_sdk::router_container::stack::{SessionIds, logging_state};
use indexmap::IndexMap;
use rstest::rstest;
use rust_decimal::Decimal;
use tokio::task::JoinSet;

use super::{SessionPrice, Upstream, collection_timeout, create_logging};
use crate::app::inference::containers::tests::provider;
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
    let timeout = collection_timeout(Some(17.25_f64)).unwrap();
    let client = upstream.client(timeout).unwrap();
    let pool = client.transport;
    assert_eq!(
        pool.async_client(None).unwrap().deadline,
        Duration::from_millis(17_250)
    );
    assert!(matches!(pool.blocking_client(None), Err(PoolError::Closed)));
    let fallback = upstream.client(None).unwrap().transport;
    assert_eq!(
        upstream
            .client(Some(Duration::ZERO))
            .unwrap()
            .transport
            .deadline,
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
    let client = upstream.client(None).unwrap();
    let logging = create_logging(&client, Some("call_1")).unwrap();
    let record = logging.into_inner().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(record.call_type, "create_container");
    assert_eq!(record.litellm_call_id, "call_1");
    let name = ContainerRouteType::ListFiles.name();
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

#[tokio::test]
async fn create_keeps_hidden_params() {
    let upstream = Upstream::new(&state_for(&empty_config()));
    let direct = DirectContainer {
        sdk: Arc::new(upstream),
    };
    let fields = serde_json::from_str(
        r#"{"name":"box","mock_response":{"id":"cntr_box","object":"container","created_at":1,"status":"running"}}"#,
    ).unwrap();
    let args = ContainerCallArgs { fields, file: None };
    let ContainerReply::Json(answer) = direct.call(ContainerRouteType::Create, args).await.unwrap()
    else {
        panic!("expected a JSON container");
    };
    assert_eq!(answer["id"], "cntr_box");
    assert!(answer["_hidden_params"].is_object());
}

#[tokio::test]
async fn rejects_negative_timeout() {
    let upstream = Upstream::new(&state_for(&empty_config()));
    let direct = DirectContainer {
        sdk: Arc::new(upstream),
    };
    let fields = serde_json::from_str(
        r#"{"timeout":-1,"mock_response":{"object":"list","data":[],"has_more":false}}"#,
    )
    .unwrap();
    let args = ContainerCallArgs { fields, file: None };
    let result = direct.call(ContainerRouteType::List, args).await;
    let Err(ContainerCallError::Sdk(ContainerSdkError::Argument { key, expected })) = result else {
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
    "GET",
    r#"{"object":"list","data":[],"has_more":false}"#
)]
#[case::upload(ContainerRouteType::UploadFile,"POST",r#"{"id":"cfile_1","object":"container.file","container_id":"cntr_1","bytes":12,"created_at":25,"path":"/a.txt","source":"user"}"#)]
#[tokio::test]
async fn explicit_file_requests(
    #[case] route: ContainerRouteType,
    #[case] method: &str,
    #[case] document: &str,
) {
    let (server, base) = provider(document);
    let upstream = Upstream::new(&state_for(&empty_config()));
    let mut call = file_call();
    call.mock_response = None;
    call.api_base = Some(base);
    if route == ContainerRouteType::UploadFile {
        call.file = Some(upload());
        let reply_file = upstream.upload_file(call).await.unwrap();
        assert_eq!(reply_file["id"], "cfile_1");
    } else {
        call.limit = Some(7);
        call.after = Some("cfile_0".to_owned());
        call.order = Some("asc".to_owned());
        let page = upstream.list_files(call).await.unwrap();
        assert_eq!(page["object"], "list");
    }
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || server.finish());
    let sent = tasks.join_next().await.unwrap().unwrap().unwrap();
    assert!(
        sent.line
            .starts_with(&format!("{method} /v1/containers/cntr_1/files"))
    );
    if route == ContainerRouteType::ListFiles {
        assert!(sent.line.contains("limit=7"));
        assert!(sent.line.contains("after=cfile_0"));
        assert!(sent.line.contains("order=asc"));
    } else {
        assert!(sent.body.contains("a.txt"));
        assert!(sent.body.contains("example"));
    }
}
