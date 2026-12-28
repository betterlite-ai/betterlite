#![cfg(test)]

use super::super::interception::{FILE_SEARCH_ENTRY, refusal_entry};
use crate::api::responses_create::error::InterceptionError;
#[test]
fn only_file_search_is_refused() {
    let file_search = InterceptionError {
        message: String::from(FILE_SEARCH_ENTRY),
    };
    assert_eq!(refusal_entry(&file_search), Some(FILE_SEARCH_ENTRY));
    let other = InterceptionError {
        message: String::from("something else"),
    };
    assert_eq!(refusal_entry(&other), None);
}
