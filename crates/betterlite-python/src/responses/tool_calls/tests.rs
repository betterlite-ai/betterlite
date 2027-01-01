#![cfg(test)]

use std::sync::Arc;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_core::api::responses_tool_namespaces::records::{
    CacheWrite, FunctionRecord, ToolCallRecord,
};
use betterlite_core::api::responses_tool_results::tool_output::store_tool_calls;
use betterlite_models::decisions::Json;
use betterlite_router_ports::completion_ports::routing::ToolCallViews;

use super::NativeToolCalls;

#[test]
fn router_views_share_sdk_cache() {
    let tool_calls = NativeToolCalls::new().unwrap();
    let views: Arc<dyn ToolCallViews> = Arc::new(tool_calls.clone());
    let fields = serde_json::from_str(r#"{"team_id":"owner"}"#).unwrap();
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    assert!(Arc::ptr_eq(&tool_calls.cache, &views.view(None)));
    assert!(Arc::ptr_eq(&tool_calls.cache, &views.view(Some(&caller))));
}

#[test]
fn clones_share_entries() {
    let tool_calls = NativeToolCalls::new().unwrap();
    let call = CacheWrite {
        key: "call_shared".to_owned(),
        value: ToolCallRecord {
            id: "call_shared".to_owned(),
            kind: "function".to_owned(),
            function: FunctionRecord {
                name: "lookup".to_owned(),
                arguments: Json::Text(r#"{"city":"Paris"}"#.to_owned()),
                status: None,
                provider_specific_fields: None,
            },
            provider_specific_fields: None,
        },
    };
    let writer = Arc::clone(&tool_calls.cache);
    let reader = Arc::clone(&tool_calls.cache);
    store_tool_calls(&writer, vec![call]);
    let expected: CacheValue = serde_json::from_str(
        r#"{"id":"call_shared","type":"function","function":{"name":"lookup","arguments":"{\"city\":\"Paris\"}"}}"#,
    )
    .unwrap();
    assert_eq!(reader.get("call_shared"), Some(expected));
    let other = NativeToolCalls::new().unwrap();
    assert!(other.cache.get("call_shared").is_none());
}
