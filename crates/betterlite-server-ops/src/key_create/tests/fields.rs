use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use serde_json::Number;

use crate::key_create::tests::support::{Harness, created};
use crate::key_persistence::input::TableName;

#[tokio::test]
async fn persisted_input_carries_the_table_and_maps() {
    let harness = Harness::default();
    created(
        harness
            .create(
                r#"{"aliases": {"a": "b"}, "config": {"c": 1}, "permissions": {"p": 2}, "model_max_budget": {"m": 3}}"#,
            )
            .await,
    );
    let input = harness.input();
    assert_eq!(input.table_name, Some(TableName::Key));
    assert_eq!(
        input.aliases.0,
        Some(BTreeMap::from([(
            "a".to_owned(),
            JsonData::String("b".to_owned())
        )]))
    );
    assert_eq!(
        input.config.0,
        Some(BTreeMap::from([(
            "c".to_owned(),
            JsonData::Number(Number::from(1_i64))
        )]))
    );
    assert_eq!(
        input.permissions.0,
        Some(BTreeMap::from([(
            "p".to_owned(),
            JsonData::Number(Number::from(2_i64))
        )]))
    );
    assert_eq!(
        input.model_max_budget.0,
        Some(BTreeMap::from([(
            "m".to_owned(),
            JsonData::Number(Number::from(3_i64))
        )]))
    );
}
