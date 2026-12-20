use betterlite_models::decisions::Json;
use rstest::rstest;

use crate::auto_router_compression::policy_from_litellm_params;

mod test_policy_for_model;

#[rstest]
#[case::absent("{}", None)]
#[case::nulls(
    r#"{"auto_router_model_compression":null,"auto_router_routing_compression":null}"#,
    None
)]
#[case::empty(r#"{"auto_router_model_compression":""}"#, Some((None,None)))]
#[case::sentinel(r#"{"auto_router_routing_compression":" nOnE\t","auto_router_model_compression":"NONE"}"#,Some((None,None)))]
#[case::names(r#"{"auto_router_routing_compression":" route ","auto_router_model_compression":"NoneSuch"}"#,Some((Some(" route "),Some("NoneSuch"))))]
#[case::spaces(r#"{"auto_router_model_compression":"  "}"#,Some((None,Some("  "))))]
#[case::non_string(r#"{"auto_router_model_compression":7}"#,Some((None,None)))]
fn test_normalization(#[case] wire: &str, #[case] expected: Option<(Option<&str>, Option<&str>)>) {
    let policy = policy_from_litellm_params(&serde_json::from_str(wire).unwrap());
    assert_eq!(
        policy
            .as_ref()
            .map(|value| (value.routing.as_deref(), value.model.as_deref())),
        expected
    );
}

#[rstest]
#[case::disabled("none", "", true)]
#[case::same("short", "short", true)]
#[case::case_sensitive("short", "Short", false)]
#[case::routing_only("route", "none", false)]
#[case::model_only("none", "model", false)]
fn test_is_same(#[case] routing: &str, #[case] model: &str, #[case] expected: bool) {
    let params = [
        (
            "auto_router_routing_compression".to_owned(),
            Json::Text(routing.to_owned()),
        ),
        (
            "auto_router_model_compression".to_owned(),
            Json::Text(model.to_owned()),
        ),
    ]
    .into_iter()
    .collect();
    assert_eq!(
        policy_from_litellm_params(&params).unwrap().is_same,
        expected
    );
}
