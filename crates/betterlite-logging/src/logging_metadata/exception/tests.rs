#![cfg(test)]

use super::failure_facts;

#[test]
fn failure_facts_keep_the_class_message_and_status() {
    let facts = failure_facts("HTTPException", "gone".to_owned(), Some(404));

    assert_eq!(facts.class_name, "HTTPException");
    assert_eq!(facts.message.as_deref(), Some("gone"));
    assert_eq!(facts.status_code, Some(404));
    assert_eq!(facts.response_status_code, Some(404));
    assert!(facts.class.is_none());
    assert!(facts.code.is_none());
    assert!(facts.headers.is_none());
    let empty = failure_facts("RuntimeError", "boom".to_owned(), None);
    assert!(empty.status_code.is_none());
    assert!(empty.response_status_code.is_none());
}
