#![cfg(test)]
use super::{Error, route_probe, rstest};
use betterlite_server_management::list_api::problem::LocPart;
#[rstest]
#[case::plugins("plugins", "[]")]
#[case::classifier("classifier_plugin", "{}")]
fn auto_router_preview_boundaries(#[case] field: &str, #[case] value: &str) {
    let body = format!(r#"{{"prompt":"hi","complexity_router_config":{{"{field}":{value}}}}}"#);
    let error = route_probe(body.as_bytes()).unwrap_err();
    let path = vec![
        LocPart::Field("complexity_router_config".to_owned()),
        LocPart::Field(field.to_owned()),
    ];
    assert!(
        matches!(error, Error::Fields(issues) | Error::Sections { issues, .. }
        if matches!(issues.as_slice(), [(location, _)] if location == &path))
    );
}
