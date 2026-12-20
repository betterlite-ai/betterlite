use super::support;
use crate::passthrough::ENDPOINT_MARKER;

#[test]
fn both_branches_carry_the_marker() {
    let scripted = support::scripted();
    let url = support::url_endpoint(&scripted, support::params(support::TARGET));
    assert_eq!(url.marker.attribute, ENDPOINT_MARKER);
    assert!(url.marker.value);
    let (adapter, _adapter_id) = support::adapter_endpoint(&scripted);
    assert_eq!(adapter.marker.attribute, ENDPOINT_MARKER);
    assert!(adapter.marker.value);
}

#[test]
fn the_marker_attribute_is_the_litellm_literal() {
    assert_eq!(ENDPOINT_MARKER, "__litellm_pass_through_endpoint__");
}
