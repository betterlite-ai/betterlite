use betterlite_db::budget_permission_rows::JsonData;

use super::super::Row;
use super::super::writes::{WriteError, key_write, user_write};

#[test]
fn unknown_fields_fail_the_write() {
    let mut key_row = Row::new();
    key_row.insert("not_a_column".to_owned(), JsonData::Null);
    let error = key_write(&key_row).err().expect("an unknown key field");
    assert!(matches!(
        error,
        WriteError::UnknownKey { field } if field == "not_a_column"
    ));

    let mut user_row = Row::new();
    user_row.insert("not_a_column".to_owned(), JsonData::Null);
    let error = user_write(&user_row).err().expect("an unknown user field");
    assert!(matches!(
        error,
        WriteError::UnknownUser { field } if field == "not_a_column"
    ));
}
