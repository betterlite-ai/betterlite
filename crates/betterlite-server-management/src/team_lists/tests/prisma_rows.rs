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
    // the generated Prisma client hands a Float column to Python as a float, so 0 reaches the body as 0.0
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
    let v2_text = serde_json::to_string(&response.teams[0]).unwrap();
    assert!(v2_text.contains("\"spend\":0.0"));
    assert!(v2_text.contains("\"max_budget\":5.0"));
    assert!(v2_text.contains("\"soft_budget\":2.5"));
    let legacy_rows = list_team(&users, &admin(), fixture.client(), &LegacyParams::default())
        .await
        .unwrap();
    let legacy_text = serde_json::to_string(&legacy_rows[0]).unwrap();
    assert!(legacy_text.contains("\"max_budget\":5.0"));
    assert!(legacy_text.contains("\"spend\":3.0"));
    assert!(legacy_text.contains("\"total_spend\":4.0"));
    let JsonData::Object(key) = &legacy_rows[0].keys[0] else {
        panic!("a stored key row is an object");
    };
    assert_eq!(key.get("models"), Some(&JsonData::Array(Vec::new())));
    let key_text = serde_json::to_string(key).unwrap();
    assert!(key_text.contains("\"spend\":0.0"));
    assert!(key_text.contains("\"total_spend\":0.0"));
    assert!(key_text.contains("\"max_budget\":7.0"));
    fixture.close().await;
}
