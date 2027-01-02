#![cfg(test)]
use super::{Error, MAX_BYTES, PreviewError, route_probe};
use betterlite_config::loader::ConfigError;
use std::error::Error as _;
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
    assert!(custom.config.unwrap().is_empty());
    body.push(b' ');
    let error = route_probe(&body).unwrap_err();
    assert!(matches!(error, Error::Invalid(PreviewError::TooLarge)));
    let secret = route_probe(br#"{"prompt":"hi","complexity_router_config":{"tiers":{"SIMPLE":{"model_name":"small","litellm_params":{"api_key":"sentinel"}}}}}"#).unwrap();
    assert!(!format!("{secret:?}").contains("sentinel"));
    route_probe(br#"{"prompt":"hi"}"#).unwrap_err();
    let incomplete =
        br#"{"prompt":"hi","complexity_router_config":{"semantic_keyword_matching":true}}"#;
    route_probe(incomplete).unwrap_err();
    let mixed = br#"{"prompt":"q","complexity_router_config":{"session_affinity_ttl_seconds":0,"capability_classifier_config":{"base_threshold":0.5,"calibration":{"version":"v","slope":1}}}}"#;
    let invalid = route_probe(mixed).unwrap_err();
    let Error::Fields(_, Some(sections)) = invalid else {
        panic!("missing validation sources");
    };
    let first = sections.source().unwrap().source().unwrap();
    assert!(first.is::<ConfigError>());
    assert!(
        matches!(sections.as_ref(), Error::Sections(_, related) if related.iter().any(|cause| {
            cause.source().unwrap().is::<serde_path_to_error::Error<serde_json::Error>>()
        }))
    );
}
