#![cfg(test)]
use super::{Error, PreviewError, route_probe, rstest};
#[rstest]
#[case::plugins("plugins", "[]")]
#[case::classifier("classifier_plugin", "{}")]
fn auto_router_preview_boundaries(#[case] field: &str, #[case] value: &str) {
    let body = format!(r#"{{"prompt":"hi","complexity_router_config":{{"{field}":{value}}}}}"#);
    let error = route_probe(body.as_bytes()).unwrap_err();
    assert!(matches!(error, Error::Invalid(PreviewError::Plugin(name)) if name == field));
}
