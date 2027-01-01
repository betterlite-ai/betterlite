#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;
use rust_decimal::Decimal;

use super::{CombinedKeyView, ViewError};
use crate::budget_permission_rows::JsonData;

// /team/new stores metadata as JSON text, which the combined key query selects alongside the key's own object.
#[test]
fn stored_team_priority_reaches_key() {
    let fields = serde_json::from_str(
        r#"{"team_id":"priority-team","team_metadata":"{\"priority\":\"high\"}","metadata":{"priority":"low"}}"#,
    )
    .unwrap();
    let view = CombinedKeyView::construct(fields, Decimal::ZERO).unwrap();
    let team = view.team_metadata.unwrap();
    assert_eq!(team.0["priority"], JsonData::String("high".to_owned()));
    assert_eq!(
        view.token.metadata.0["priority"],
        JsonData::String("low".to_owned())
    );
}

#[test]
fn native_team_metadata_keeps_nested_limits() {
    let fields = serde_json::from_str(
        r#"{"team_metadata":{"priority":"high","model_rpm_limit":{"limited-chat":0}},"team_model_max_budget":"{}"}"#,
    )
    .unwrap();
    let view = CombinedKeyView::construct(fields, Decimal::ZERO).unwrap();
    let metadata = view.team_metadata.unwrap();
    let limits = serde_json::from_str::<JsonData>(r#"{"limited-chat":0}"#).unwrap();
    assert_eq!(metadata.0["model_rpm_limit"], limits);
    assert_eq!(metadata.0["priority"], JsonData::String("high".to_owned()));
    assert!(view.team_model_max_budget.unwrap().0.is_empty());
}

#[test]
fn null_team_metadata_means_no_team_priority() {
    let fields = BTreeMap::from([("team_metadata".to_owned(), JsonData::Null)]);
    let view = CombinedKeyView::construct(fields, Decimal::ZERO).unwrap();
    assert!(view.team_metadata.is_none());
}

#[rstest]
#[case::truncated("{")]
#[case::encoded_null("null")]
#[case::array("[]")]
#[case::duplicate(r#"{"priority":"high","priority":"low"}"#)]
#[case::double_encoded(r#""{}""#)]
fn rejects_invalid_team_metadata(#[case] text: &str) {
    let stored = JsonData::String(text.to_owned());
    let fields = BTreeMap::from([("team_metadata".to_owned(), stored)]);
    assert!(matches!(
        CombinedKeyView::construct(fields, Decimal::ZERO),
        Err(ViewError::TeamMetadata(_))
    ));
}
