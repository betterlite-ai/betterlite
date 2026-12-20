use rstest::rstest;

use super::super::{catalog, markers};
use crate::auto_router_compression::policy_for_model;
use crate::auto_router_compression::view::MarkerLookup;
use crate::deployment_catalog::types::CandidateView as _;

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
fn tag_priority(#[case] tags: &[&str], #[case] expected: &str) {
    let rows = catalog(ROWS);
    let requested = tags.iter().copied().map(str::to_owned).collect::<Vec<_>>();
    let policy = policy_for_model(Some(&markers(&rows)), "alias", &requested)
        .unwrap()
        .unwrap();
    assert_eq!(policy.model.as_deref(), Some(expected));
}

#[test]
fn no_marker() {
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
fn team_public_name() {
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
fn preserves_marker_candidates() {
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
