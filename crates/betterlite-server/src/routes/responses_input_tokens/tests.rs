#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use rstest::rstest;
use serde_json::from_str;
use tower::ServiceExt as _;

use super::routes;
use super::unbuilt::UnbuiltCompact;
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::responses_input_tokens::COMPACT_PATHS;
use crate::api::responses_input_tokens::ports::{CompactCall, CompactProcessing as _};
use crate::auth::auth_key_lookup::tests::master_caller;
use crate::management_effects::wrapper::default_management_auth;
use crate::pre_call::failure::PreCallFailure;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall as _, PreCallInput};
use crate::pre_call_step::{PreCallSettings, PreCallStep};
use crate::routes::tests::state_for;

const ROUTE_CONFIG: &str = "model_list:\n  - model_name: compact-test\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: https://upstream.mock\n      api_key: sk-upstream\ngeneral_settings:\n  master_key: sk-route-test\n";
const COMPACT_BODY: &str = r#"{"model":"gpt-4o","input":"Hello"}"#;
const NOT_BUILT: &str = "the acompact_responses processor is not built yet";

// B014 and B934 replace the unbuilt port; until then every mounted compact alias answers its 500
#[rstest]
#[case::primary("/v1/responses/compact")]
#[case::alias("/responses/compact")]
#[case::openai_alias("/openai/v1/responses/compact")]
#[tokio::test]
async fn every_compact_alias_reports_the_unbuilt_processor(#[case] path: &'static str) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(ROUTE_CONFIG)
    .unwrap();
    let state = state_for(&config);
    let router = routes(&state);
    let request = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .extension(master_caller())
        .body(Body::from(COMPACT_BODY))
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["detail"], NOT_BUILT);
}

// the port itself: the pre-call step hands over a logging state and the processor answers its failure
#[tokio::test]
async fn the_unbuilt_processor_rejects_the_compact_call() {
    let data: JsonMap = from_str(COMPACT_BODY).unwrap();
    let request = Request::builder()
        .method(Method::POST)
        .uri(COMPACT_PATHS[0])
        .body(())
        .unwrap();
    let (parts, _body) = request.into_parts();
    let auth = default_management_auth(None).unwrap();
    let key = MessagesKey::new(&auth).unwrap();
    let redactor = Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap());
    let step = PreCallStep::<MessagesKey>::standalone(PreCallSettings::default(), redactor);
    let input = PreCallInput {
        data,
        request: &parts,
        key: &key,
        route_type: RouteType::CompactResponses,
        version: Some("1.0.0-test"),
        model: None,
        skip_guardrails: false,
    };
    let output = step.pre_call(input).await.unwrap();
    let call = CompactCall {
        data: &output.data,
        logging: output.logging,
        request: &parts,
        key: &auth,
        route_type: RouteType::CompactResponses,
        version: "1.0.0-test",
        model: None,
    };
    let Err(PreCallFailure::Proxy(exception)) = UnbuiltCompact.process(call).await else {
        panic!("the unbuilt processor answered a success");
    };
    assert_eq!(exception.message, NOT_BUILT);
}
