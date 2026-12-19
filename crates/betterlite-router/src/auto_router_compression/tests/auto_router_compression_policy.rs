use crate::auto_router_compression::view::MarkerLookup;
use crate::deployment_catalog::types::CandidateView as _;
use betterlite_models::decisions::Json;
use rstest::rstest;

use super::{catalog, markers};
use crate::auto_router_compression::{policy_for_model, policy_from_litellm_params};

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

const ROWS: &[&str] = &[
    r#"{"model":"openai/auto_router/x","auto_router_model_compression":"ordinary","tags":["red"]}"#,
    r#"{"model":"auto_router/x","tags":[],"auto_router_model_compression":"base"}"#,
    r#"{"model":"auto_router/x","tags":["red"]}"#,
    r#"{"model":"auto_router/y","tags":["red","blue"],"auto_router_model_compression":"both"}"#,
    r#"{"model":"auto_router/z","tags":["red"],"auto_router_model_compression":"first"}"#,
    r#"{"model":"auto_router/z","tags":["red"],"auto_router_model_compression":"last"}"#,
    r#"{"model":"auto_router/y","auto_router_model_compression":"other"}"#,
];

#[rstest]
#[case::superset(&["red","blue","other"],"both")]
#[case::partial(&["red"],"first")]
#[case::other(&["blue"],"base")]
#[case::empty(&[],"base")]
fn test_policy_for_model(#[case] tags: &[&str], #[case] expected: &str) {
    let rows = catalog(ROWS);
    let requested = tags.iter().copied().map(str::to_owned).collect::<Vec<_>>();
    let policy = policy_for_model(Some(&markers(&rows)), "alias", &requested)
        .unwrap()
        .unwrap();
    assert_eq!(policy.model.as_deref(), Some(expected));
}

#[test]
fn test_policy_for_model_no_marker() {
    let rows = catalog(&[
        r#"{"model":"auto_router/x","tags":["private"],"auto_router_model_compression":"other"}"#,
        r#"{"model":"auto_router","auto_router_model_compression":"wrong"}"#,
        r#"{"model":"auto_router/x"}"#,
    ]);
    assert_eq!(
        policy_for_model(Some(&markers(&rows)), "group", &[]).unwrap(),
        None
    );
    assert_eq!(policy_for_model(None, "group", &[]).unwrap(), None);
    let others = catalog(ROWS);
    assert_eq!(
        policy_for_model(Some(&markers(&others)), "wrong", &[]).unwrap(),
        None
    );
}

#[test]
fn test_policy_for_model_team() {
    let mut rows = catalog(ROWS);
    let mut team = rows.models.first().unwrap().clone();
    team.model_name = "team-private".to_owned();
    team.model_info =
        serde_json::from_str(r#"{"team_id":"owner","team_public_model_name":"group"}"#).unwrap();
    team.litellm_params = serde_json::from_str(
        r#"{"model":"auto_router/team","auto_router_model_compression":"none"}"#,
    )
    .unwrap();
    rows.push(team);
    let mut scoped = markers(&rows);
    scoped.authority.team_id = Some("owner");
    let policy = policy_for_model(Some(&scoped), "alias", &[])
        .unwrap()
        .unwrap();
    assert_eq!(policy.model, None);
    assert_eq!(policy.routing, None);
    assert!(policy.is_same);
}

#[test]
fn test_policy_for_model_preserves_marker_candidates() {
    let rows = catalog(ROWS);
    let view = MarkerLookup;
    assert_eq!(view.default_fallback(), None);
    assert_eq!(view.inferred_provider("alias"), None);
    assert_eq!(view.routing_group("alias", None), None);
    assert_eq!(
        view.filter_access_groups("alias", rows.models.clone(), None),
        rows.models
    );
    assert_eq!(
        view.filter_reserved(rows.models.clone(), None).unwrap(),
        rows.models
    );
}
