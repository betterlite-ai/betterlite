#![cfg(test)]

use super::MAX_BYTES;
use super::{PreviewError, route_probe};
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;

#[rstest]
#[case::prompt(
    r#""prompt":" hi ""#,
    r#"{"messages":[{"role":"user","content":" hi "}]}"#
)]
#[case::turn(
    r#""messages":[{"role":"user","content":" hi "}],"system":null,"tools":null"#,
    r#"{"messages":[{"role":"user","content":" hi "}]}"#
)]
#[case::blocks(r#""messages":[{"role":"other","content":[{}],"extra":true},{"role":"assistant","content":null}],"tools":[],"system":[{"text":"s"}]"#, r#"{"messages":[{"role":"other","content":[{}],"extra":true},{"role":"assistant","content":null}],"tools":[],"system":[{"text":"s"}]}"#)]
#[case::missing_content(
    r#""messages":[{"role":"assistant"}],"system":"s""#,
    r#"{"messages":[{"role":"assistant"}],"system":"s"}"#
)]
fn auto_router_preview_behaviors(#[case] fields: &str, #[case] expected: &str) {
    let body = format!(r#"{{"complexity_router_config":{{}},{fields}}}"#);
    let request = route_probe(body.as_bytes()).unwrap();
    assert_eq!(request.router_name, "auto_router_routing_test");
    assert_eq!(
        request.body,
        serde_json::from_str::<JsonObject>(expected).unwrap()
    );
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
#[case::empty_id(r#""prompt":"hi","saved_model_id":"""#)]
#[case::system(r#""prompt":"hi","system":false"#)]
#[case::tools(r#""prompt":"hi","tools":[123]"#)]
fn auto_router_preview_boundaries(#[case] fields: &str) {
    let body = format!(r#"{{"complexity_router_config":{{}},{fields}}}"#);
    let error = route_probe(body.as_bytes()).unwrap_err();
    assert_eq!(error.rejection().status.as_u16(), 422);
    assert!(matches!(error, PreviewError::Body(_)));
}

mod limits {
    use super::{MAX_BYTES, PreviewError, route_probe};
    #[test]
    fn auto_router_preview_boundaries() {
        let mut body = br#"{"prompt":"hi","complexity_router_config":{}}"#.to_vec();
        body.resize(MAX_BYTES, b' ');
        route_probe(&body).unwrap();
        let custom = route_probe(br#"{"prompt":"q","router_name":"","team_id":"t","default_model":"m","saved_model_id":"id","complexity_router_config":{"plugins":null}}"#).unwrap();
        assert_eq!(custom.router_name, "");
        assert_eq!(custom.default_model.as_deref(), Some("m"));
        assert_eq!(custom.saved_model_id.as_deref(), Some("id"));
        assert_eq!(custom.team_id.as_deref(), Some("t"));
        assert!(custom.config.is_empty());
        body.push(b' ');
        assert!(matches!(route_probe(&body), Err(PreviewError::TooLarge)));
        route_probe(br#"{"prompt":"hi"}"#).unwrap_err();
        route_probe(
            br#"{"prompt":"hi","complexity_router_config":{"semantic_keyword_matching":true}}"#,
        )
        .unwrap_err();
    }
}
mod plugins {
    use super::{PreviewError, route_probe, rstest};
    #[rstest]
    #[case::plugins("plugins", "[]")]
    #[case::classifier("classifier_plugin", "{}")]
    fn auto_router_preview_boundaries(#[case] field: &str, #[case] value: &str) {
        let body = format!(r#"{{"prompt":"hi","complexity_router_config":{{"{field}":{value}}}}}"#);
        let error = route_probe(body.as_bytes()).unwrap_err();
        assert!(matches!(error, PreviewError::Plugin(name) if name == field));
    }
}
