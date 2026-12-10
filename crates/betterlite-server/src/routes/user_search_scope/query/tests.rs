#![cfg(test)]

use super::decode_query;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_management::user_search_scope::SearchParams;
use rstest::rstest;

fn body(raw: &str) -> JsonValue {
    serde_json::to_value(decode_query(Some(raw)).unwrap_err()).unwrap()
}

#[test]
fn defaults_when_absent() {
    assert_eq!(decode_query(None).unwrap(), SearchParams::default());
    assert_eq!(decode_query(Some("")).unwrap(), SearchParams::default());
}

#[test]
fn binds_optional_strings_and_last_repeat_wins() {
    let params = decode_query(Some(
        "user_id=alice&user_id=bob&user_email=&search=x%20y&team_id=t1&page=2&page_size=10",
    ))
    .unwrap();
    assert_eq!(params.user_id.as_deref(), Some("bob"));
    assert_eq!(params.user_email.as_deref(), Some(""));
    assert_eq!(params.search.as_deref(), Some("x y"));
    assert_eq!(params.team_id.as_deref(), Some("t1"));
    assert_eq!(params.page, 2);
    assert_eq!(params.page_size, 10);
}

#[rstest]
#[case::zero("page=0")]
#[case::negative("page=-3")]
fn page_minimum_is_one(#[case] raw: &str) {
    assert_eq!(
        body(raw),
        serde_json::json!({
            "detail": [{
                "type": "greater_than_equal",
                "loc": ["query", "page"],
                "msg": "Input should be greater than or equal to 1",
            }]
        })
    );
    assert_eq!(decode_query(Some("page=1")).unwrap().page, 1);
}

#[test]
fn page_size_range_is_one_to_hundred() {
    assert_eq!(
        body("page_size=0"),
        serde_json::json!({
            "detail": [{
                "type": "greater_than_equal",
                "loc": ["query", "page_size"],
                "msg": "Input should be greater than or equal to 1",
            }]
        })
    );
    assert_eq!(
        body("page_size=101"),
        serde_json::json!({
            "detail": [{
                "type": "less_than_equal",
                "loc": ["query", "page_size"],
                "msg": "Input should be less than or equal to 100",
            }]
        })
    );
    assert_eq!(decode_query(Some("page_size=1")).unwrap().page_size, 1);
    assert_eq!(decode_query(Some("page_size=100")).unwrap().page_size, 100);
}

#[rstest]
#[case::text("page=abc")]
#[case::empty_page("page=")]
#[case::float("page=1.5")]
#[case::page_size_text("page_size=first")]
fn non_integers_are_int_parsing_errors(#[case] raw: &str) {
    let field = raw.split('=').next().unwrap();
    assert_eq!(
        body(raw),
        serde_json::json!({
            "detail": [{
                "type": "int_parsing",
                "loc": ["query", field],
                "msg": "Input should be a valid integer, unable to parse string as an integer",
            }]
        })
    );
}

#[test]
fn pydantic_integer_forms_are_accepted() {
    assert_eq!(decode_query(Some("page=%202%20")).unwrap().page, 2);
    assert_eq!(decode_query(Some("page=%2B3")).unwrap().page, 3);
    assert_eq!(decode_query(Some("page=4.0")).unwrap().page, 4);
    assert_eq!(decode_query(Some("page=1_0")).unwrap().page, 10);
}

#[test]
fn overflowing_page_saturates_and_both_fields_report_together() {
    assert_eq!(
        decode_query(Some("page=999999999999999999999999"))
            .unwrap()
            .page,
        i64::MAX
    );
    assert_eq!(
        decode_query(Some("page=-999999999999999999999999"))
            .unwrap()
            .page,
        i64::MIN
    );
    assert_eq!(
        body("page=0&page_size=101"),
        serde_json::json!({
            "detail": [
                {
                    "type": "greater_than_equal",
                    "loc": ["query", "page"],
                    "msg": "Input should be greater than or equal to 1",
                },
                {
                    "type": "less_than_equal",
                    "loc": ["query", "page_size"],
                    "msg": "Input should be less than or equal to 100",
                },
            ]
        })
    );
}
