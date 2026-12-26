#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use rust_decimal::Decimal;

use crate::key_create::effects::SoftBudget;
use crate::key_create::rows::create_soft_budget_row;
use crate::key_create::tests::postgres::number;
use crate::key_create::tests::postgres::permission_fields;
use crate::key_persistence::fixtures::database::TestDatabase;
use betterlite_server_management::object_permissions::error::ObjectPermissionError;
use betterlite_server_management::object_permissions::update::set_object_permission;

mod caller;
mod defaults;
mod delegation;
mod errors;
mod events;
mod fields;
mod guards;
mod postgres;
mod resources;
mod server;
mod support;

// the postgres-tests check selects these two tests by their module-root nextest names
#[tokio::test]
async fn postgres_pinned_rows() {
    let database = TestDatabase::start().await.expect("the test database");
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
        .expect("the row read")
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

    let kept = database.budget_row(&budget_id).await;
    assert!(kept.expect("the row read").is_some());
    database.close().await.expect("the database closes");
}

#[tokio::test]
async fn postgres_failure_effects() {
    // budget_retained_after_permission_failure: the failed insert leaves the soft-budget row in place
    let database = TestDatabase::start().await.expect("the test database");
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
    let without_pool = PostgresStore { pool: None };
    let failed_client = PrismaClient {
        writer: &without_pool,
        reader: database.store(),
        availability: &availability,
    };
    let mut fields = permission_fields(JsonData::Object(BTreeMap::new()));
    let failed = set_object_permission(&mut fields, Some(failed_client), &[]).await;
    assert!(matches!(
        failed,
        Err(ObjectPermissionError::Database(TableError::Database(
            DbError::NoDbConnected
        )))
    ));
    assert!(!fields.contains_key("object_permission_id"));
    assert!(
        database
            .budget_row(&budget_id)
            .await
            .expect("the row read")
            .is_some()
    );
    database.close().await.expect("the database closes");
}
