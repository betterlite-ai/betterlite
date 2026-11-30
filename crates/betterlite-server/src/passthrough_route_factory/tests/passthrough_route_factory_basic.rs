use super::super::EndpointKind;
use super::support;
use crate::passthrough::ENDPOINT_MARKER;

#[test]
fn a_url_target_produces_a_url_branch() {
    let scripted = support::scripted();
    let mut route_params = support::params(support::TARGET);
    route_params.config_file_path = Some("config.yaml".to_owned());
    let service = support::service(&scripted);
    let endpoint = support::endpoint(&scripted, service, route_params, None);
    match &endpoint.kind {
        EndpointKind::Url(_branch) => {}
        EndpointKind::Adapter { .. } => panic!("the target should be a URL"),
    }
    assert_eq!(endpoint.marker.attribute, ENDPOINT_MARKER);
    assert!(endpoint.marker.value);
    assert_eq!(
        scripted.state().resolved,
        vec![(support::TARGET.to_owned(), Some("config.yaml".to_owned()))]
    );
}

#[test]
fn an_adapter_target_produces_an_adapter_branch() {
    let scripted = support::scripted();
    let (endpoint, adapter_id) = support::adapter_endpoint(&scripted);
    match &endpoint.kind {
        EndpointKind::Adapter {
            adapter_id: built_id,
            ..
        } => assert_eq!(built_id, &adapter_id),
        EndpointKind::Url(_branch) => panic!("the target should resolve to an adapter"),
    }
    assert_eq!(adapter_id.len(), 36);
    assert_eq!(endpoint.marker.attribute, ENDPOINT_MARKER);
    assert_eq!(scripted.state().installed.len(), 1);
    assert_eq!(scripted.state().installed[0].0, adapter_id);
}
