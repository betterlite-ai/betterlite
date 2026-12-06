use super::*;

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
    // an integral float in each table tells a float column from jsonb's integer spelling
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
    let users = user_lookup(&fixture.store);
    let response = list_team_v2(&users, &admin(), fixture.client(), &v2_params())
        .await
        .unwrap();
    let v2_body: FloatBody = wire(&response.teams[0]);
    assert_eq!(v2_body.spend, 0.0);
    assert_eq!(v2_body.max_budget, Some(5.0));
    assert_eq!(v2_body.soft_budget, Some(2.5));
    let legacy_rows = list_team(&users, &admin(), fixture.client(), &LegacyParams::default())
        .await
        .unwrap();
    let legacy_body: FloatBody = wire(&legacy_rows[0]);
    assert_eq!(legacy_body.spend, 0.0);
    assert_eq!(legacy_body.max_budget, Some(5.0));
    assert_eq!(legacy_body.team_memberships[0].current, 3.0);
    assert_eq!(legacy_body.team_memberships[0].lifetime, 4.0);
    assert!(legacy_body.keys[0].models.is_empty());
    assert_eq!(legacy_body.keys[0].spend, 0.0);
    assert_eq!(legacy_body.keys[0].total_spend, 0.0);
    assert_eq!(legacy_body.keys[0].max_budget, Some(7.0));
    fixture.close().await;
}

// the float fields of a body, read back so the numbers compare by value, not by text
#[derive(serde::Deserialize)]
struct FloatBody {
    spend: f64,
    max_budget: Option<f64>,
    soft_budget: Option<f64>,
    #[serde(default)]
    team_memberships: Vec<FloatMembership>,
    #[serde(default)]
    keys: Vec<FloatKey>,
}

#[derive(serde::Deserialize)]
struct FloatMembership {
    #[serde(rename = "spend")]
    current: f64,
    #[serde(rename = "total_spend")]
    lifetime: f64,
}

#[derive(serde::Deserialize)]
struct FloatKey {
    models: Vec<JsonData>,
    spend: f64,
    total_spend: f64,
    max_budget: Option<f64>,
}

fn wire<T, U>(value: &T) -> U
where
    T: serde::Serialize + ?Sized,
    U: serde::de::DeserializeOwned,
{
    serde_json::from_str(&serde_json::to_string(value).unwrap()).unwrap()
}
