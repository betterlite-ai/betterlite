use betterlite_db::team_repository::decoder::TeamRecordError;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::team_delete::archive::{DeletedTeam, deleted_records};
use crate::team_list_query::TeamListQueryError;

use super::*;

#[tokio::test]
async fn deleted_page_reads_archive() {
    let team: LiteLLMTeamTable = serde_json::from_str(
        r#"{
            "team_id":"retired", "team_alias":"Retired", "spend":4,
            "members_with_roles":[{"user_id":"ann","role":"user"}],
            "metadata":{"cost_center":"ops"}, "model_spend":{"gpt-4o":4},
            "model_max_budget":{"gpt-4o":10}, "router_settings":{"num_retries":2}
        }"#,
    )
    .unwrap();
    let fixture = database("").await;
    archive_team(&fixture, &team).await;
    let users = user_lookup(&fixture.store);
    let mut params = v2_params();
    params.status = Some("deleted".to_owned());
    let response = list_team_v2(&users, &admin(), fixture.client(), &params)
        .await
        .unwrap();
    let [TeamListEntry::Deleted(row)] = response.teams.as_slice() else {
        panic!("one archived row is expected");
    };
    assert_eq!(row.audit.id.as_deref(), Some("archive-id"));
    assert_eq!(row.audit.deleted_by.as_deref(), Some("owner"));
    assert!(row.audit.deleted_at.is_some());
    let fields = &row.team.fields;
    assert_eq!(fields.base.team_id, team.fields.base.team_id);
    assert_eq!(
        fields.base.members_with_roles,
        team.fields.base.members_with_roles
    );
    assert_eq!(fields.base.metadata, team.fields.base.metadata);
    assert_eq!(fields.model_spend, team.fields.model_spend);
    assert_eq!(fields.model_max_budget, team.fields.model_max_budget);
    assert_eq!(
        fields.base.router_settings,
        team.fields.base.router_settings
    );
    fixture.close().await;
}

async fn archive_team(fixture: &Fixture, team: &LiteLLMTeamTable) {
    let records = deleted_records(&[DeletedTeam {
        team,
        deleted_at: DateTime::<Utc>::UNIX_EPOCH,
        deleted_by: Some("owner"),
        deleted_by_api_key: None,
        litellm_changed_by: None,
    }])
    .unwrap();
    let payload = serde_json::to_string(&records[0]).unwrap();
    fixture
        .store
        .session()
        .await
        .unwrap()
        .execute(
            r#"INSERT INTO "LiteLLM_DeletedTeamTable"
               SELECT * FROM jsonb_populate_record(NULL::"LiteLLM_DeletedTeamTable",
                   $1::text::jsonb || '{"id":"archive-id"}'::jsonb)"#,
            &[&payload],
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn malformed_archive_names_field() {
    let fixture = database(
        r#"INSERT INTO "LiteLLM_DeletedTeamTable" (id, team_id, model_spend)
           VALUES ('archive-id', 'retired', to_jsonb('bad'::text))"#,
    )
    .await;
    let users = user_lookup(&fixture.store);
    let mut params = v2_params();
    params.status = Some("deleted".to_owned());
    let error = list_team_v2(&users, &admin(), fixture.client(), &params)
        .await
        .unwrap_err();
    let TeamListError::Query(TeamListQueryError::Record(TeamRecordError::Field { field, .. })) =
        error
    else {
        panic!("expected an invalid stored field");
    };
    assert_eq!(field, "model_spend");
    fixture.close().await;
}

#[tokio::test]
async fn live_page_counts_json_roster() {
    let fixture = database(
        r#"INSERT INTO "LiteLLM_TeamTable" (team_id, members_with_roles, model_spend)
           VALUES ('live', to_jsonb('[{"user_id":"ann","role":"user"}]'::text), to_jsonb('{}'::text))"#,
    )
    .await;
    let users = user_lookup(&fixture.store);
    let response = list_team_v2(&users, &admin(), fixture.client(), &v2_params())
        .await
        .unwrap();
    let entry = item(&response.teams[0]);
    assert_eq!(entry.members_count, 1);
    let roster = &entry.team.fields.base.members_with_roles;
    assert_eq!(roster[0].base.user_id.as_deref(), Some("ann"));
    fixture.close().await;
}

#[tokio::test]
async fn null_required_lists_read_as_empty() {
    // the generated Prisma client validates a NULL required list into [] before either list route decodes the row
    let fixture = database(&raw_team_insert("raw", "Raw", "[]", "2024-01-01 00:00:00")).await;
    let users = user_lookup(&fixture.store);
    let response = list_team_v2(&users, &admin(), fixture.client(), &v2_params())
        .await
        .unwrap();
    let v2_row = item(&response.teams[0]);
    assert!(v2_row.team.fields.base.admins.is_empty());
    assert!(v2_row.team.fields.base.members.is_empty());
    assert!(v2_row.team.fields.base.models.is_empty());
    let legacy_rows = list_team(&users, &admin(), fixture.client(), &LegacyParams::default())
        .await
        .unwrap();
    let legacy_row = &legacy_rows[0].team.fields.base;
    assert!(legacy_row.admins.is_empty());
    assert!(legacy_row.members.is_empty());
    assert!(legacy_row.models.is_empty());
    fixture.close().await;
}

#[tokio::test]
async fn stored_floats_read_as_floats() {
    // the generated Prisma client hands a Float column to Python as a float, so every list body carries the numeric value
    let fixture = database(
        &[
            team_insert("t1", "One", None, &["u1"], "2024-01-01 00:00:00"),
            membership_row_insert("u1", "t1"),
            key_insert("k1", "t1"),
        ]
        .concat(),
    )
    .await;
    // a non-zero value in every table proves each body carries the stored number, not a default
    store_floats(&fixture).await;
    let users = user_lookup(&fixture.store);
    let response = list_team_v2(&users, &admin(), fixture.client(), &v2_params())
        .await
        .unwrap();
    let v2_body = wire(&response.teams[0]);
    assert_eq!(v2_body.spend, Decimal::ZERO);
    assert_eq!(v2_body.max_budget, Some(Decimal::new(5, 0)));
    assert_eq!(v2_body.soft_budget, Some(Decimal::new(25, 1)));
    let legacy_rows = list_team(&users, &admin(), fixture.client(), &LegacyParams::default())
        .await
        .unwrap();
    let legacy_body = wire(&legacy_rows[0]);
    assert_eq!(legacy_body.spend, Decimal::ZERO);
    assert_eq!(legacy_body.max_budget, Some(Decimal::new(5, 0)));
    assert_eq!(legacy_body.team_memberships[0].current, Decimal::new(3, 0));
    assert_eq!(legacy_body.team_memberships[0].lifetime, Decimal::new(4, 0));
    assert!(legacy_body.keys[0].models.is_empty());
    assert_eq!(legacy_body.keys[0].spend, Decimal::ZERO);
    assert_eq!(legacy_body.keys[0].total_spend, Decimal::ZERO);
    assert_eq!(legacy_body.keys[0].max_budget, Some(Decimal::new(7, 0)));
    fixture.close().await;
}

async fn store_floats(fixture: &Fixture) {
    fixture
        .execute(
            "UPDATE \"LiteLLM_TeamTable\" SET \"max_budget\" = 5, \"soft_budget\" = 2.5 WHERE \"team_id\" = 't1';",
        )
        .await;
    fixture
        .execute(
            "UPDATE \"LiteLLM_VerificationToken\" SET \"max_budget\" = 7 WHERE \"token\" = 'k1';",
        )
        .await;
    fixture
        .execute(
            "UPDATE \"LiteLLM_TeamMembership\" SET \"spend\" = 3, \"total_spend\" = 4 WHERE \"user_id\" = 'u1' AND \"team_id\" = 't1';",
        )
        .await;
}

// the money fields of a body, read back as decimals so the numbers compare by value, not by text
#[derive(Deserialize)]
struct FloatBody {
    spend: Decimal,
    max_budget: Option<Decimal>,
    soft_budget: Option<Decimal>,
    #[serde(default)]
    team_memberships: Vec<FloatMembership>,
    #[serde(default)]
    keys: Vec<FloatKey>,
}

#[derive(Deserialize)]
struct FloatMembership {
    #[serde(rename = "spend")]
    current: Decimal,
    #[serde(rename = "total_spend")]
    lifetime: Decimal,
}

#[derive(Deserialize)]
struct FloatKey {
    models: Vec<JsonData>,
    spend: Decimal,
    total_spend: Decimal,
    max_budget: Option<Decimal>,
}

fn wire<T>(value: &T) -> FloatBody
where
    T: Serialize + ?Sized,
{
    serde_json::from_str(&serde_json::to_string(value).unwrap()).unwrap()
}
