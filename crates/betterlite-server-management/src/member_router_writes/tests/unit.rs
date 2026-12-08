#![cfg(test)]

use std::collections::BTreeMap;

use axum::http::StatusCode;
use betterlite_auth::auth_key_budgets::spend::SpendReader as _;
use betterlite_auth::budget_primitives::window_start::DurationParser as _;
use betterlite_auth::current_spend::{SpendQuery, WindowDescriptors};
use betterlite_auth::membership_load::error::MembershipLoadError;
use betterlite_auth::team_budget_admission::sources::{
    DefaultBudgetSource as _, MembershipSource as _,
};
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use chrono::DateTime;
use rust_decimal::Decimal;

use super::support::{json_value, obj};
use crate::member_router_writes::body::{StoredRow, config_of, info_set, object, text};
use crate::member_router_writes::caller::MemberRouterCaller;
use crate::member_router_writes::error::MemberRouterError;
use crate::member_router_writes::fixtures::scenario::input::{FailureInput, Scenario};
use crate::member_router_writes::fixtures::wiring::{
    NoDefaults, NoDurations, NoMemberships, NoSpend,
};
use crate::member_router_writes::fixtures::{TeamSpec, caller, team};
use crate::model_write_fields::error::Detail;

#[test]
fn text_reads_only_text() {
    assert_eq!(text(Some(&json_value(r#""x""#))), Some("x"));
    assert_eq!(text(None), None);
    assert_eq!(text(Some(&json_value("null"))), None);
    assert_eq!(text(Some(&json_value("7"))), None);
    assert_eq!(text(Some(&json_value("[]"))), None);
}

#[test]
fn object_reads_only_objects() {
    let fields = obj(r#"{"a": 1}"#);
    assert_eq!(object(Some(&json_value(r#"{"a": 1}"#))), Some(&fields));
    assert_eq!(object(None), None);
    assert_eq!(object(Some(&json_value("[]"))), None);
}

#[test]
fn config_of_skips_missing_and_null_values() {
    let params = obj(r#"{"complexity_router_config": {"tiers": {}}}"#);
    assert_eq!(config_of(&params), Some(json_value(r#"{"tiers": {}}"#)));
    assert_eq!(
        config_of(&obj(r#"{"complexity_router_config": null}"#)),
        None
    );
    assert_eq!(config_of(&obj("{}")), None);
}

#[test]
fn info_set_records_the_id_and_the_team() {
    let info = info_set(&obj(r#"{"team_id": "team-1", "extra": true}"#));
    assert!(info.fields_set.contains("id"));
    assert_eq!(info.id, None);
    assert_eq!(info.team_id.as_deref(), Some("team-1"));
    assert_eq!(
        info_set(&obj(r#"{"id": "router-1"}"#)).id.as_deref(),
        Some("router-1")
    );
    assert_eq!(info_set(&obj(r#"{"id": 42}"#)).id.as_deref(), Some("42"));
    assert_eq!(info_set(&obj(r#"{"id": -7}"#)).id.as_deref(), Some("-7"));
    assert_eq!(info_set(&obj(r#"{"id": 1.5}"#)).id, None);
    assert_eq!(info_set(&obj(r#"{"id": null}"#)).id, None);
}

#[test]
fn stored_row_parses_defaults() {
    let row = StoredRow::parse(&obj(r#"{"model_name": "my-router"}"#)).unwrap();
    assert_eq!(row.model_name, "my-router");
    assert!(row.params.is_empty());
    assert!(row.info.is_empty());
    assert_eq!(row.created_by, None);
    assert_eq!(row.updated_at, None);
}

#[test]
fn stored_row_reads_its_timestamp() {
    let row = StoredRow::parse(&obj(
        r#"{"model_name": "my-router", "updated_at": "2024-01-01T00:00:00+00:00"}"#,
    ))
    .unwrap();
    let expected =
        Timestamp::Aware(DateTime::parse_from_rfc3339("2024-01-01T00:00:00+00:00").unwrap());
    assert_eq!(row.updated_at, Some(expected));
}

#[test]
fn stored_row_refuses_a_missing_model_name() {
    let error = StoredRow::parse(&obj(r#"{"created_by": "user-1"}"#)).unwrap_err();
    assert_eq!(
        error.to_string(),
        "model_name does not have the type this request field accepts"
    );
}

#[test]
fn a_scoped_caller_carries_the_team_and_drops_its_key() {
    let auth = caller(&obj(
        r#"{"user_id": "user-1", "user_role": "internal_user", "team_id": "team-1", "api_key": "sk-1"}"#,
    ))
    .unwrap();
    let profile = MemberRouterCaller::read(&auth).unwrap();
    assert_eq!(profile.user_id.as_deref(), Some("user-1"));
    assert_eq!(profile.user_role, Some(UserRole::InternalUser));
    let table = team(&TeamSpec {
        team_id: "team-1",
        models: &["gpt-4o-mini"],
        members: &[],
        permissions: Some(&["/auto_router/manage"]),
        blocked: false,
        organization_id: None,
        aliases: &[],
    })
    .unwrap();
    let aliases = BTreeMap::from([("fast".to_owned(), "gpt-4o-mini".to_owned())]);
    let scoped = profile.scoped(&table, &aliases).unwrap();
    let reread = MemberRouterCaller::read(&scoped).unwrap();
    assert_eq!(reread.team_id.as_deref(), Some("team-1"));
    assert_ne!(
        reread.fields.get("api_key"),
        Some(&JsonData::String("sk-1".to_owned()))
    );
    let models = JsonData::Array(vec![JsonData::String("gpt-4o-mini".to_owned())]);
    assert_eq!(reread.fields.get("team_models"), Some(&models));
    let model_aliases = JsonData::Object(BTreeMap::from([(
        "fast".to_owned(),
        JsonData::String("gpt-4o-mini".to_owned()),
    )]));
    assert_eq!(
        reread.fields.get("team_model_aliases"),
        Some(&model_aliases)
    );
}

#[test]
fn a_refusal_keeps_its_status_and_message() {
    let refusal = MemberRouterError::TeamDenied.rejection().unwrap();
    assert_eq!(refusal.status, StatusCode::FORBIDDEN);
    assert_eq!(
        refusal.detail,
        Detail::Message("This team does not allow you to manage your own auto routers.".to_owned())
    );
    let invalid = MemberRouterError::invalid("litellm_params.model")
        .rejection()
        .unwrap();
    assert_eq!(invalid.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        invalid.detail,
        Detail::Message(
            "litellm_params.model does not have the type this request field accepts".to_owned()
        )
    );
    assert_eq!(
        MemberRouterError::MembershipRead(MembershipLoadError::NoDatabase).rejection(),
        None
    );
}

#[tokio::test]
async fn the_spend_reader_returns_its_configured_spend() {
    let reader = NoSpend {
        spend: Decimal::ONE,
    };
    let query = SpendQuery {
        counter_key: "key",
        fallback_spend: Decimal::ZERO,
        max_budget: None,
        window: WindowDescriptors {
            entity_type: None,
            entity_id: None,
            duration: None,
            start: None,
        },
        fallback_authoritative: false,
    };
    assert_eq!(reader.read_spend(&query).await.unwrap(), Decimal::ONE);
}

#[test]
fn the_duration_parser_never_parses_a_duration() {
    assert_eq!(NoDurations.seconds("1h", DateTime::UNIX_EPOCH), None);
}

#[tokio::test]
async fn the_default_budget_source_keeps_no_default() {
    assert_eq!(
        NoDefaults.team_member_default("budget-1").await.unwrap(),
        None
    );
}

#[tokio::test]
async fn the_membership_source_loads_no_membership() {
    assert_eq!(
        NoMemberships
            .team_membership("user-1", "team-1")
            .await
            .unwrap(),
        None
    );
}

#[test]
fn a_scenario_defaults_its_team_and_its_objects() {
    let scenario: Scenario = serde_json::from_str(
        r#"{"caller": {"user_id": "user-1"}, "write": {"kind": "create", "deployment": {}}}"#,
    )
    .unwrap();
    assert_eq!(scenario.team.team_id, "team-1");
    assert_eq!(
        scenario.team.permissions,
        Some(vec!["/auto_router/manage".to_owned()])
    );
    assert!(scenario.objects);
    assert_eq!(scenario.failure, FailureInput::None);
}
