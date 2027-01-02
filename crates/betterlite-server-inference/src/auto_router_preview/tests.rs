#![cfg(test)]

use super::{
    Error, PreviewError, Request,
    router_preview_validation::{MAX_BYTES, parse},
};
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;

fn route_probe(bytes: &[u8]) -> Result<Request, Error> {
    let mut request: Request = parse(bytes)?;
    request.validate(|_| Ok(()))?;
    Ok(request)
}

const ASK: &str = r#"{"messages":[{"role":"user","content":" hi "}]}"#;
const TURN: &str = r#""messages":[{"role":"user","content":" hi "}],"system":null,"tools":null"#;
#[rstest]
#[case::prompt(r#""prompt":" hi ""#, ASK)]
#[case::turn(TURN, ASK)]
#[case::blocks(r#""messages":[{"role":"other","content":[{}],"extra":true,"tool_call_id":15},{"role":"assistant","content":null}],"tools":[],"system":[{"text":"s"}]"#, r#"{"messages":[{"role":"other","content":[{}],"extra":true,"tool_call_id":15},{"role":"assistant","content":null}],"tools":[],"system":[{"text":"s"}]}"#)]
#[case::missing_content(
    r#""messages":[{"role":"assistant"}],"system":"s""#,
    r#"{"messages":[{"role":"assistant"}],"system":"s"}"#
)]
fn auto_router_preview_behaviors(#[case] fields: &str, #[case] expected: &str) {
    let body = format!(r#"{{"complexity_router_config":{{}},{fields}}}"#);
    let request = route_probe(body.as_bytes()).unwrap();
    assert_eq!(request.router_name, "auto_router_routing_test");
    let wire: JsonObject = serde_json::from_str(expected).unwrap();
    assert_eq!(request.body, wire);
}

#[rstest]
#[case::both(r#""prompt":"hi","messages":[{"role":"user"}]"#)]
#[case::neither(r#""prompt":null"#)]
#[case::blank(r#""prompt":"  ""#)]
#[case::empty(r#""messages":[]"#)]
#[case::missing_role(r#""messages":[{}]"#)]
#[case::blank_role(r#""messages":[{"role":"user"},{"role":" "}]"#)]
#[case::role_type(r#""messages":[{"role":1}]"#)]
#[case::content(r#""messages":[{"role":"user","content":{}}]"#)]
#[case::system(r#""prompt":"hi","system":false"#)]
#[case::tools(r#""prompt":"hi","tools":[123]"#)]
fn auto_router_preview_boundaries(#[case] fields: &str) {
    let body = format!(r#"{{"complexity_router_config":{{}},{fields}}}"#);
    let error = route_probe(body.as_bytes()).unwrap_err();
    if let Error::Fields(issues, None) = error {
        assert_eq!(issues.len(), 1);
        let issue = issues.first().unwrap();
        assert_eq!(issue.kind, "value_error");
        assert!(issue.msg.starts_with("messages["));
    } else {
        assert!(matches!(error, Error::Invalid(PreviewError::Body(_))));
    }
}

#[path = "tests/limits.rs"]
mod limits;
#[path = "tests/plugins.rs"]
mod plugins;

#[path = "fixtures/catalog.rs"]
mod catalog;
#[path = "tests/saved.rs"]
mod saved;
