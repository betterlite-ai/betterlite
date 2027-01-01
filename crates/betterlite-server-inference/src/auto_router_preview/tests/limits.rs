#![cfg(test)]
use super::{Error, MAX_BYTES, PreviewError, route_probe};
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
    let error = route_probe(&body).unwrap_err();
    assert!(matches!(error, Error::Invalid(PreviewError::TooLarge)));
    let secret = route_probe(br#"{"prompt":"hi","complexity_router_config":{"tiers":{"SIMPLE":{"model_name":"small","litellm_params":{"api_key":"sentinel"}}}}}"#).unwrap();
    assert!(!format!("{secret:?}").contains("sentinel"));
    route_probe(br#"{"prompt":"hi"}"#).unwrap_err();
    let incomplete =
        br#"{"prompt":"hi","complexity_router_config":{"semantic_keyword_matching":true}}"#;
    route_probe(incomplete).unwrap_err();
}
