use std::collections::BTreeMap;

use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use rust_decimal::Decimal;
use tokio_postgres::types::ToSql;

use crate::key_create::effects::SoftBudget;
use crate::key_create::rows::create_soft_budget_row;
use crate::key_fields::decode::TypedValue;
use crate::key_fields::response::GenerateKeyResponse;
use crate::key_persistence::fixtures::database::{SeedKey, TestDatabase};
use crate::key_policy_fields::unique_alias::enforce_unique_key_alias;
use crate::object_permissions::update::set_object_permission;

fn number(value: Option<&JsonData>) -> f64 {
    match value {
        Some(JsonData::Number(found)) => found.as_f64().expect("a double"),
        other => panic!("expected a number, got {other:?}"),
    }
}

fn permission_fields(permission: JsonData) -> BTreeMap<String, JsonData> {
    BTreeMap::from([("object_permission".to_owned(), permission)])
}

async fn permission_row_exists(database: &TestDatabase, object_permission_id: &str) -> bool {
    let parameters: [&(dyn ToSql + Sync); 1] = [&object_permission_id];
    let session = database.store().session().await.expect("a session");
    let found = session
        .query_opt(
            r#"SELECT object_permission_id FROM "LiteLLM_ObjectPermissionTable" WHERE object_permission_id = $1"#,
            &parameters,
        )
        .await
        .expect("the permission read");
    found.is_some()
}

#[tokio::test]
async fn postgres_pinned_rows() {
    let database = TestDatabase::start().await;
    let availability = Availability::default();
    let client = PrismaClient {
        writer: database.store(),
        reader: database.store(),
        availability: &availability,
    };
    let model_max_budget = BTreeMap::from([(
        "gpt-4".to_owned(),
        JsonData::Number(serde_json::Number::from_f64(0.5).expect("a finite double")),
    )]);
    let budget = SoftBudget {
        soft_budget: Decimal::new(5, 0),
        model_max_budget: &model_max_budget,
        created_by: Some("caller"),
    };
    let budget_id = create_soft_budget_row(Some(client), budget)
        .await
        .expect("the budget insert")
        .expect("a generated budget id");
    let row = database
        .budget_row(&budget_id)
        .await
        .expect("the budget row");
    assert_eq!(number(row.get("soft_budget")).to_bits(), 5.0_f64.to_bits());
    assert_eq!(
        row.get("created_by"),
        Some(&JsonData::String("caller".to_owned()))
    );
    assert_eq!(
        row.get("model_max_budget"),
        Some(&JsonData::Object(model_max_budget.clone()))
    );

    assert!(database.budget_row(&budget_id).await.is_some());
    database.close().await;
}

#[tokio::test]
async fn postgres_permission_row() {
    let database = TestDatabase::start().await;
    let availability = Availability::default();
    let client = PrismaClient {
        writer: database.store(),
        reader: database.store(),
        availability: &availability,
    };
    let mut fields = permission_fields(JsonData::Object(BTreeMap::new()));
    set_object_permission(&mut fields, Some(client), &[])
        .await
        .expect("the permission insert");
    let permission_id = match fields.get("object_permission_id") {
        Some(JsonData::String(id)) => id.clone(),
        other => panic!("expected a permission id, got {other:?}"),
    };
    assert!(!fields.contains_key("object_permission"));
    assert!(permission_row_exists(&database, &permission_id).await);
    database.close().await;
}

#[tokio::test]
async fn postgres_failure_effects() {
    // a permission insert that fails after the soft-budget write leaves the budget row in place
    let database = TestDatabase::start().await;
    let availability = Availability::default();
    let client = PrismaClient {
        writer: database.store(),
        reader: database.store(),
        availability: &availability,
    };
    let empty = BTreeMap::new();
    let budget = SoftBudget {
        soft_budget: Decimal::new(7, 0),
        model_max_budget: &empty,
        created_by: Some("caller"),
    };
    let budget_id = create_soft_budget_row(Some(client), budget)
        .await
        .expect("the budget insert")
        .expect("a generated budget id");
    let mut fields = permission_fields(JsonData::Object(BTreeMap::from([(
        "mcp_servers".to_owned(),
        JsonData::Array(vec![JsonData::String("server".to_owned())]),
    )])));
    let failed = set_object_permission(&mut fields, Some(client), &[]).await;
    assert!(failed.is_err());
    assert!(database.budget_row(&budget_id).await.is_some());
    database.close().await;
}

#[tokio::test]
async fn postgres_duplicate_alias_keeps_permission() {
    // a duplicate alias rejection leaves the permission row the create already wrote
    let database = TestDatabase::start().await;
    let availability = Availability::default();
    let client = PrismaClient {
        writer: database.store(),
        reader: database.store(),
        availability: &availability,
    };
    let mut alias_fields = permission_fields(JsonData::Object(BTreeMap::new()));
    set_object_permission(&mut alias_fields, Some(client), &[])
        .await
        .expect("the permission insert");
    let permission_id = match alias_fields.get("object_permission_id") {
        Some(JsonData::String(id)) => id.clone(),
        other => panic!("expected a permission id, got {other:?}"),
    };
    database
        .seed_key(SeedKey {
            token: "seed-token",
            key_alias: Some("taken"),
            budget_id: None,
        })
        .await;
    let duplicate = enforce_unique_key_alias(Some("taken"), Some(database.store()), None).await;
    assert!(duplicate.is_err());
    assert!(permission_row_exists(&database, &permission_id).await);
    database.close().await;
}

#[tokio::test]
async fn postgres_decode_failure_keeps_key() {
    // a response decode failure leaves the persisted key row untouched
    let database = TestDatabase::start().await;
    database
        .seed_key(SeedKey {
            token: "kept-token",
            key_alias: Some("kept"),
            budget_id: None,
        })
        .await;
    let row = BTreeMap::from([(
        "spend".to_owned(),
        JsonData::Number(serde_json::Number::from(1_i64)),
    )]);
    let decode_failed = GenerateKeyResponse::read(&TypedValue {
        json: JsonData::Object(row),
    });
    assert!(decode_failed.is_err());
    assert_eq!(database.key_count("kept-token").await, 1);
    database.close().await;
}
