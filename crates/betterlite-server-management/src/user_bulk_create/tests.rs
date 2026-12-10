#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_config::sections::auth_user_lookup::DefaultUserParams;
use betterlite_config::sections::user_fields::Settings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::key_fields::decode::decode_group;

use crate::bulk_user_write::user_row::UserRow;
use crate::user_fields::new_user::update_new_user_params;

#[test]
fn preparation_preserves_configured_role() {
    let defaults = DefaultUserParams {
        values: serde_json::from_str(r#"{"user_role":"custom_internal_role"}"#).unwrap(),
    };
    let mut fields = BTreeMap::from([
        (
            "user_id".to_owned(),
            JsonData::String("new-user".to_owned()),
        ),
        ("user_role".to_owned(), JsonData::Null),
        ("auto_create_key".to_owned(), JsonData::Bool(false)),
    ]);
    update_new_user_params(&Settings::default(), Some(&defaults), &mut fields, None);
    assert_eq!(
        fields.get("user_role"),
        Some(&JsonData::String("custom_internal_role".to_owned()))
    );
    // Bulk preparation validates the defaulted data with _UserRow, whose role is str | None.
    let row: UserRow = decode_group(&fields).unwrap();
    assert_eq!(row.user_id, "new-user");
    assert_eq!(
        row.user_role.map(|role| role.to_string()).as_deref(),
        Some("custom_internal_role")
    );
}
