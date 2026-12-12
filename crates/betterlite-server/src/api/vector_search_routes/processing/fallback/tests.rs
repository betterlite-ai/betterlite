#![cfg(test)]

use std::collections::BTreeMap;

use axum::body::Body;
use axum::http::Request;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_router::fallback_attempts::hops::{HopRequest, HopSource as _};
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::routing_retries::attempt::AttemptDispatch as _;
use betterlite_server_management::model_listing::access::KeyModelFields;

use super::{Call, Search};
use crate::api::vector_file_routes::processing::ProcessorSettings;
use crate::api::vector_search_routes::route_state;
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::{PreCall as _, PreCallInput};
use crate::routes::tests::state_for;

#[tokio::test]
async fn retry_group_availability() {
    let yaml = "model_list:
  - model_name: pool
    litellm_params: {model: openai/first}
  - model_name: pool
    litellm_params: {model: openai/second}";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(yaml)
    .unwrap();
    let state = route_state(&state_for(&config), ProcessorSettings::default());
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let (request, _) = Request::post("/vector_stores/vs_a/search")
        .body(Body::empty())
        .unwrap()
        .into_parts();
    let input = PreCallInput {
        data: serde_json::from_str(r#"{"model":"pool","query":"hello"}"#).unwrap(),
        request: &request,
        key: &key,
        route_type: RouteType::VectorStoreSearch,
        version: None,
        model: None,
        skip_guardrails: false,
    };
    let mut admitted = state.step.pre_call(input).await.unwrap();
    let mut call = Call {
        state: &state,
        stores: state.stores.as_ref().unwrap(),
        router: state.catalog.as_deref().unwrap(),
        key: &key,
        caller: KeyModelFields::from_key(&key).unwrap(),
        logging: &mut admitted.logging,
    };
    let mut source = Search {
        call: &mut call,
        data: admitted.data,
        original: None,
    };
    assert_eq!(source.model_group_size("pool"), 2);
    let hop = HopRequest {
        model_group: "pool".to_owned(),
        request: JsonMap::from([("mock_testing_rate_limit_error".to_owned(), Json::Bool(true))]),
    };
    let mut dispatch = source.dispatch(&hop);
    let availability = dispatch.availability().await.unwrap();
    assert_eq!(availability.all_deployments, 2);
    assert_eq!(availability.healthy_deployments, 2);
    assert!(matches!(
        dispatch.mock_rate_limit("pool"),
        Err(ErrorClass::RateLimit(_))
    ));
    dispatch.mock_rate_limit("pool").unwrap();
}
