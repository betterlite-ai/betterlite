#![cfg(test)]

use std::sync::PoisonError;
use std::time::Duration;

use betterlite_core::api::container_file_endpoints::call::{
    ContainerFileCall, DEFAULT_PROVIDER, DEFAULT_TIMEOUT_SECONDS,
};
use betterlite_core::api::container_router_calls::types::{ContainerRouteType, ContainerSdkError};
use betterlite_http::proxy::pool::PoolError;
use betterlite_models::decisions::Json;
use betterlite_openai::containers::container_file_http::transport::ClientSource as _;
use betterlite_openai::containers::costs::ContainerCosts as _;
use betterlite_sdk::router_container::sdk::ContainerSdk as _;
use indexmap::IndexMap;
use rust_decimal::Decimal;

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
    let pool = upstream.pool(Some(Duration::from_secs(17))).unwrap();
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

#[tokio::test]
async fn file_sdk_preserves_json() {
    let state = state_for(&empty_config());
    let upstream = Upstream::new(&state);
    let mut call = ContainerFileCall {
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
        litellm_call_id: None,
        extra: IndexMap::new(),
    };
    let list = upstream.list_files(call.clone()).await.unwrap();
    assert_eq!(list["object"], "list");
    let file = r#"{"id":"cfile_1","object":"container.file","container_id":"cntr_1","bytes":12,"created_at":25,"path":"/a.txt","source":"user"}"#;
    call.mock_response = Some(serde_json::from_str(file).unwrap());
    call.file_id = Some("file_1".to_owned());
    let uploaded = upstream.upload_file(call).await.unwrap();
    assert_eq!(uploaded["id"], "cfile_1");
}

#[test]
fn logging_preserves_correlation() {
    let state = state_for(&empty_config());
    let upstream = Upstream::new(&state);
    let route = ContainerRouteType::Create.name();
    let logging = upstream.logging(route, Some("call_1")).unwrap();
    let record = logging.into_inner().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(record.call_type, "create_container");
    assert_eq!(record.litellm_call_id, "call_1");
}

#[test]
fn rejects_negative_timeout() {
    let state = state_for(&empty_config());
    let upstream = Upstream::new(&state);
    let route = ContainerRouteType::List.name();
    let logging = upstream.logging(route, None).unwrap();
    let result = upstream.collection(&logging, Some(-1.0_f64));
    let Err(ContainerSdkError::Argument { key, expected }) = result else {
        panic!("invalid timeout must fail before dispatch");
    };
    assert_eq!(key, "timeout");
    assert_eq!(expected, "seconds");
}
