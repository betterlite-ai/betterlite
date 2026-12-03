use super::internal_error;

#[test]
fn internal_failures_become_vertex_500_errors() {
    let error = internal_error("bad response body");
    assert_eq!(error.status_code, 500);
    assert_eq!(error.message, "bad response body");
}
