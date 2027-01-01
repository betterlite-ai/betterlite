use std::collections::BTreeMap;

use axum::http::{HeaderMap, Method, Uri};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::server_state;
use crate::app::pass_through::routes::deps::adapters::UrlTargets;
use crate::passthrough_route_factory::ports::{
    AdapterCall, AdapterRoute, Adapters as _, CompletionRuntime as _, CustomHeaderCall, EnrichCall,
    RequestView,
};

#[test]
fn targets_resolve_no_adapter_and_recognize_no_model() {
    assert!(
        UrlTargets
            .resolve("custom_callbacks.handler", None)
            .is_none()
    );
    assert!(!UrlTargets.is_recognized_model("gpt-4o"));
    assert!(UrlTargets.router().is_none());
}

#[tokio::test]
async fn every_adapter_call_answers_an_internal_error() {
    let state = server_state();
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let (method, uri, headers) = (Method::POST, Uri::from_static("/adapter"), HeaderMap::new());
    let (data, general_settings) = (JsonMap::new(), JsonMap::new());
    let enrich = EnrichCall {
        data: JsonMap::new(),
        request: RequestView {
            method: &method,
            uri: &uri,
            headers: &headers,
        },
        key: &caller,
        general_settings: &general_settings,
        version: None,
        proxy_config: &state.shared.proxy_config,
    };
    let completion = AdapterCall {
        route: AdapterRoute::Direct,
        data: &data,
    };
    let refusals = [
        UrlTargets.add_litellm_data(enrich).await.unwrap_err(),
        UrlTargets
            .pre_call_hook(&caller, JsonMap::new(), "pass_through_endpoint")
            .await
            .unwrap_err(),
        UrlTargets.adapter_completion(completion).await.unwrap_err(),
    ];
    let kinds: Vec<&str> = refusals
        .iter()
        .map(|refusal| refusal.error_type.as_str())
        .collect();
    assert_eq!(kinds, ["internal_server_error"; 3]);
}

#[test]
fn adapter_headers_answer_an_internal_error() {
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let header_call = CustomHeaderCall {
        key: &caller,
        model_id: None,
        cache_key: None,
        api_base: None,
        version: None,
        response_cost: None,
    };
    let error = UrlTargets.custom_headers(header_call).unwrap_err();
    assert_eq!(error.error_type, "internal_server_error");
}
