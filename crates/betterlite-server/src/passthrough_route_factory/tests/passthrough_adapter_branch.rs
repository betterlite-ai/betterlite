use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;

use super::super::EndpointKind;
use super::super::ports::{AdapterAnswer, AdapterRoute, CompletionAdapter};
use super::super::testing::StubAdapter;
use super::support;

#[tokio::test]
async fn the_endpoint_calls_the_completion_adapter_with_the_adapter_id() {
    let scripted = support::scripted();
    let (endpoint, adapter_id) = support::adapter_endpoint(&scripted);
    let mut request = support::request(r#"{"model": "gpt-4"}"#);
    support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
    let state = scripted.state();
    let (route, data) = &state.adapter_called[0];
    assert_eq!(*route, AdapterRoute::Router);
    assert_eq!(data["adapter_id"].as_str(), Some(adapter_id.as_str()));
}

#[tokio::test]
async fn the_installed_adapter_is_the_resolved_one() {
    let scripted = support::scripted();
    let adapter: Arc<dyn CompletionAdapter> = Arc::new(StubAdapter);
    scripted.state().adapter = Some(Arc::clone(&adapter));
    let service = support::service(&scripted);
    let endpoint = support::endpoint(
        &scripted,
        service,
        support::params(support::ADAPTER_TARGET),
        None,
    );
    match &endpoint.kind {
        EndpointKind::Adapter { .. } => {}
        EndpointKind::Url(_branch) => panic!("the target should resolve to an adapter"),
    }
    let state = scripted.state();
    assert_eq!(state.installed.len(), 1);
    assert!(Arc::ptr_eq(&state.installed[0].1, &adapter));
}

#[tokio::test]
async fn the_endpoint_returns_the_adapter_body() {
    let scripted = support::scripted();
    scripted.state().answer = AdapterAnswer {
        body: support::json(r#"{"id": "chatcmpl-1"}"#),
        hidden_params: None,
    };
    let (endpoint, _adapter_id) = support::adapter_endpoint(&scripted);
    let mut request = support::request(r#"{"model": "gpt-4"}"#);
    let response = support::call_default(&endpoint, &mut request)
        .await
        .unwrap();
    assert_eq!(
        support::json_body(response).await,
        support::json(r#"{"id": "chatcmpl-1"}"#)
    );
    assert_eq!(
        support::first_adapter_data(&scripted)["scripted_enrichment"],
        JsonValue::Bool(true)
    );
}
