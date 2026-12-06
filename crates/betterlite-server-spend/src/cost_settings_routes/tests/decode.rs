use betterlite_config::sections::settings::JsonValue;
use rstest::rstest;
use rust_decimal::Decimal;

use crate::cost_settings_routes::decode::CostManagementBody;
use crate::cost_settings_routes::decode::CostManagementKind;
use crate::cost_settings_routes::decode::CostManagementKind::{BlockUnpriced, Discount, Margin};
use crate::cost_settings_routes::decode::DecodeError;
use crate::cost_settings_routes::decode::LocPart;
use crate::cost_settings_routes::decode::MarginAmount;
use crate::cost_settings_routes::decode::ValidationIssue;
use crate::cost_settings_routes::decode::decode_cost_management_body;
use crate::cost_settings_routes::decode::decode_request_body;

fn decode(value: &JsonValue, kind: CostManagementKind) -> Result<CostManagementBody, DecodeError> {
    decode_cost_management_body(value.to_string().as_bytes(), kind)
}

fn issue(kind: &'static str, loc: &[&str], msg: &'static str) -> ValidationIssue {
    let mut parts = Vec::with_capacity(loc.len());
    for part in loc {
        parts.push(LocPart::Field((*part).to_owned()));
    }
    ValidationIssue {
        kind,
        loc: parts,
        msg,
    }
}

fn decimal(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn assert_switch(value: &JsonValue, expected: bool) {
    assert_eq!(
        decode(value, BlockUnpriced),
        Ok(CostManagementBody::BlockUnpriced { enabled: expected }),
        "{value}"
    );
}

fn assert_dict_type(value: &JsonValue) {
    assert_eq!(
        decode(value, Discount),
        Err(DecodeError::Validation(vec![issue(
            "dict_type",
            &["body"],
            "Input should be a valid dictionary"
        )])),
        "{value}"
    );
}

#[test]
fn discount_coerces_booleans_numbers_and_numeric_strings() {
    let body = decode(
        &serde_json::json!({"openai": true, "anthropic": false, "vertex_ai": 0.5, "gemini": " .25 ", "mistral": "1_000"}),
        Discount,
    );
    let Ok(CostManagementBody::Discount(amounts)) = body else {
        panic!("the discount map decodes: {body:?}");
    };
    assert_eq!(amounts.get("openai"), Some(&Decimal::ONE));
    assert_eq!(amounts.get("anthropic"), Some(&Decimal::ZERO));
    assert_eq!(amounts.get("vertex_ai"), Some(&decimal("0.5")));
    assert_eq!(amounts.get("gemini"), Some(&decimal("0.25")));
    assert_eq!(amounts.get("mistral"), Some(&decimal("1000")));
}

#[test]
fn numeric_strings_follow_python_float_digit_separators() {
    let body = decode(
        &serde_json::json!({"openai": "1_000", "anthropic": "1_000.5"}),
        Discount,
    );
    let Ok(CostManagementBody::Discount(amounts)) = body else {
        panic!("separated digits decode: {body:?}");
    };
    assert_eq!(amounts.get("openai"), Some(&decimal("1000")));
    assert_eq!(amounts.get("anthropic"), Some(&decimal("1000.5")));
    let broken = decode(&serde_json::json!({"openai": "1__0"}), Discount);
    assert_eq!(
        broken,
        Err(DecodeError::Validation(vec![issue(
            "float_parsing",
            &["body", "openai"],
            "Input should be a valid number, unable to parse string as a number"
        )])),
        "an underscore outside two digits stays unparsable, as Python's float() has it"
    );
}

#[test]
fn discount_reports_the_pydantic_float_error_for_non_numbers() {
    let body = decode(
        &serde_json::json!({"openai": null, "vertex_ai": [1], "azure": "abc"}),
        Discount,
    );
    let Err(DecodeError::Validation(issues)) = body else {
        panic!("non-numbers are validation errors: {body:?}");
    };
    assert_eq!(
        issues,
        vec![
            issue(
                "float_parsing",
                &["body", "azure"],
                "Input should be a valid number, unable to parse string as a number"
            ),
            issue(
                "float_type",
                &["body", "openai"],
                "Input should be a valid number"
            ),
            issue(
                "float_type",
                &["body", "vertex_ai"],
                "Input should be a valid number"
            ),
        ]
    );
}

#[test]
fn nonfinite_and_unrepresentable_amounts_are_rejected_before_validation() {
    let special = decode(&serde_json::json!({"openai": "nan"}), Discount);
    assert!(matches!(special, Err(DecodeError::Unrepresentable { .. })));
    let infinity = decode(&serde_json::json!({"openai": "-Infinity"}), Discount);
    assert!(matches!(infinity, Err(DecodeError::Unrepresentable { .. })));
    let huge = decode_cost_management_body(br#"{"openai": 1e400}"#, Discount);
    assert!(matches!(huge, Err(DecodeError::Unrepresentable { .. })));
}

#[test]
fn malformed_and_missing_bodies_use_the_fastapi_envelopes() {
    assert_invalid_body_positions();
    assert_missing_and_null_bodies();
}

fn assert_invalid_body_positions() {
    let malformed = decode_cost_management_body(b"{bad", Discount);
    assert_eq!(
        malformed,
        Err(DecodeError::Validation(vec![ValidationIssue {
            kind: "json_invalid",
            loc: vec![LocPart::Field("body".to_owned()), LocPart::Index(1)],
            msg: "JSON decode error",
        }]))
    );
    let shifted = decode_cost_management_body(b" {bad", Discount);
    assert_eq!(
        shifted,
        Err(DecodeError::Validation(vec![ValidationIssue {
            kind: "json_invalid",
            loc: vec![LocPart::Field("body".to_owned()), LocPart::Index(2)],
            msg: "JSON decode error",
        }])),
        "the position counts the bytes before the offending token"
    );
    let multiline = decode_cost_management_body(b"{\n bad", Discount);
    assert_eq!(
        multiline,
        Err(DecodeError::Validation(vec![ValidationIssue {
            kind: "json_invalid",
            loc: vec![LocPart::Field("body".to_owned()), LocPart::Index(3)],
            msg: "JSON decode error",
        }])),
        "a later line adds the bytes of every line before it"
    );
}

fn assert_missing_and_null_bodies() {
    let missing = decode_cost_management_body(b"", Discount);
    assert_eq!(
        missing,
        Err(DecodeError::Validation(vec![issue(
            "missing",
            &["body"],
            "Field required"
        )]))
    );
    let null = decode(&JsonValue::Null, Margin);
    assert_eq!(
        null,
        Err(DecodeError::Validation(vec![issue(
            "dict_type",
            &["body"],
            "Input should be a valid dictionary"
        )])),
        "an explicit null body reaches Pydantic as None, which a dict field rejects as dict_type"
    );
    let null_switch = decode(&JsonValue::Null, BlockUnpriced);
    assert_eq!(
        null_switch,
        Err(DecodeError::Validation(vec![issue(
            "model_attributes_type",
            &["body"],
            "Input should be a valid dictionary or object to extract fields from"
        )])),
        "an explicit null body for the switch model rejects as model_attributes_type"
    );
}

#[rstest]
#[case::json("application/json")]
#[case::json_with_charset("application/json; charset=utf-8")]
#[case::mixed_case("Application/JSON")]
#[case::vendor_json("application/vnd.api+json")]
fn json_content_types_send_the_body_through_pydantic_json(#[case] content_type: &str) {
    let json = br#"{"openai": 0.2}"#;
    assert!(
        matches!(
            decode_request_body(json, Some(content_type), Discount),
            Ok(CostManagementBody::Discount(_))
        ),
        "{content_type}"
    );
}

#[rstest]
#[case::absent(None)]
#[case::text_plain(Some("text/plain"))]
#[case::text_json(Some("text/json"))]
#[case::application_xml(Some("application/xml"))]
fn other_content_types_leave_the_body_to_pydantic_as_bytes(#[case] content_type: Option<&str>) {
    let json = br#"{"openai": 0.2}"#;
    assert_eq!(
        decode_request_body(json, content_type, Discount),
        Err(DecodeError::Validation(vec![issue(
            "dict_type",
            &["body"],
            "Input should be a valid dictionary"
        )])),
        "{content_type:?}"
    );
}

#[test]
fn non_json_content_type_envelopes_match_pydantic() {
    assert_eq!(
        decode_request_body(br#"{"enabled": true}"#, Some("text/plain"), BlockUnpriced),
        Err(DecodeError::Validation(vec![issue(
            "model_attributes_type",
            &["body"],
            "Input should be a valid dictionary or object to extract fields from"
        )]))
    );
    assert_eq!(
        decode_request_body(b"", Some("text/plain"), Discount),
        Err(DecodeError::Validation(vec![issue(
            "missing",
            &["body"],
            "Field required"
        )])),
        "an empty body is missing before the content type is considered"
    );
}

#[test]
fn margin_objects_keep_unknown_numeric_fields() {
    let body = decode(
        &serde_json::json!({"openai": {"percentage": 5, "fixed_amount": "0.001", "mode": 1}}),
        Margin,
    );
    let Ok(CostManagementBody::Margin(amounts)) = body else {
        panic!("the margin map decodes: {body:?}");
    };
    let Some(MarginAmount::Fields(fields)) = amounts.get("openai") else {
        panic!("the provider keeps its object form");
    };
    assert_eq!(fields.get("percentage"), Some(&decimal("5")));
    assert_eq!(fields.get("fixed_amount"), Some(&decimal("0.001")));
    assert_eq!(fields.get("mode"), Some(&Decimal::ONE));
}

#[test]
fn margin_reports_the_union_errors_for_both_branches() {
    let body = decode(
        &serde_json::json!({"openai": [], "vertex_ai": {"percentage": "abc"}}),
        Margin,
    );
    let Err(DecodeError::Validation(issues)) = body else {
        panic!("the union collects both branches: {body:?}");
    };
    assert_eq!(
        issues,
        vec![
            issue(
                "float_type",
                &["body", "openai", "float"],
                "Input should be a valid number"
            ),
            issue(
                "dict_type",
                &["body", "openai", "dict[str,float]"],
                "Input should be a valid dictionary"
            ),
            issue(
                "float_type",
                &["body", "vertex_ai", "float"],
                "Input should be a valid number"
            ),
            issue(
                "float_parsing",
                &["body", "vertex_ai", "dict[str,float]", "percentage"],
                "Input should be a valid number, unable to parse string as a number"
            ),
        ]
    );
}

#[test]
fn margin_scalars_and_empty_objects_decode() {
    let body = decode(&serde_json::json!({"global": 5, "openai": {}}), Margin);
    let Ok(CostManagementBody::Margin(amounts)) = body else {
        panic!("the margin map decodes: {body:?}");
    };
    assert_eq!(
        amounts.get("global"),
        Some(&MarginAmount::Percentage(decimal("5")))
    );
    assert_eq!(
        amounts.get("openai"),
        Some(&MarginAmount::Fields(Default::default()))
    );
}

#[test]
fn switch_parses_pydantic_boolean_forms() {
    assert_switch(&serde_json::json!({"enabled": true}), true);
    assert_switch(&serde_json::json!({"enabled": "TRUE"}), true);
    assert_switch(&serde_json::json!({"enabled": "t"}), true);
    assert_switch(&serde_json::json!({"enabled": "on"}), true);
    assert_switch(&serde_json::json!({"enabled": 1}), true);
    assert_switch(&serde_json::json!({"enabled": "true"}), true);
    assert_switch(&serde_json::json!({"enabled": "yes"}), true);
    assert_switch(&serde_json::json!({"enabled": "y"}), true);
    assert_switch(&serde_json::json!({"enabled": "1"}), true);
    assert_switch(&serde_json::json!({"enabled": false}), false);
    assert_switch(&serde_json::json!({"enabled": "F"}), false);
    assert_switch(&serde_json::json!({"enabled": "off"}), false);
    assert_switch(&serde_json::json!({"enabled": 0}), false);
    assert_switch(&serde_json::json!({"enabled": "false"}), false);
    assert_switch(&serde_json::json!({"enabled": "no"}), false);
    assert_switch(&serde_json::json!({"enabled": "n"}), false);
    assert_switch(&serde_json::json!({"enabled": "0"}), false);
}

#[rstest]
#[case::exponent_without_digits("1e")]
#[case::letters("1eabc")]
#[case::two_dots("1.2.3")]
#[case::leading_underscore("_1")]
#[case::trailing_underscore("1_")]
fn numeric_text_shape_rules_match_python_float(#[case] text: &str) {
    let broken = decode(&serde_json::json!({"openai": text}), Discount);
    assert_eq!(
        broken,
        Err(DecodeError::Validation(vec![issue(
            "float_parsing",
            &["body", "openai"],
            "Input should be a valid number, unable to parse string as a number"
        )])),
        "{text}"
    );
}

#[test]
fn a_dotted_overflow_is_unrepresentable_money() {
    let overflow = decode(&serde_json::json!({"openai": "1.0e400"}), Discount);
    assert!(
        matches!(overflow, Err(DecodeError::Unrepresentable { .. })),
        "a dotted overflow stays shaped and finite-money rejected: {overflow:?}"
    );
}

#[test]
fn switch_rejects_missing_and_unparsable_values() {
    let missing = decode(&serde_json::json!({}), BlockUnpriced);
    assert_eq!(
        missing,
        Err(DecodeError::Validation(vec![issue(
            "missing",
            &["body", "enabled"],
            "Field required"
        )]))
    );
    let unparsed = decode(&serde_json::json!({"enabled": " true "}), BlockUnpriced);
    assert_eq!(
        unparsed,
        Err(DecodeError::Validation(vec![issue(
            "bool_parsing",
            &["body", "enabled"],
            "Input should be a valid boolean, unable to interpret input"
        )]))
    );
    let wrong = decode(&serde_json::json!({"enabled": null}), BlockUnpriced);
    assert_eq!(
        wrong,
        Err(DecodeError::Validation(vec![issue(
            "bool_type",
            &["body", "enabled"],
            "Input should be a valid boolean"
        )]))
    );
    let not_a_model = decode(&serde_json::json!([]), BlockUnpriced);
    assert_eq!(
        not_a_model,
        Err(DecodeError::Validation(vec![issue(
            "model_attributes_type",
            &["body"],
            "Input should be a valid dictionary or object to extract fields from"
        )]))
    );
}

#[test]
fn switch_reports_pydantic_number_error_kinds() {
    assert_integral_numbers_take_the_boolean_parser();
    assert_fractional_and_huge_numbers_are_type_errors();
}

fn assert_integral_numbers_take_the_boolean_parser() {
    let integral = decode(&serde_json::json!({"enabled": 2}), BlockUnpriced);
    assert_eq!(
        integral,
        Err(DecodeError::Validation(vec![issue(
            "bool_parsing",
            &["body", "enabled"],
            "Input should be a valid boolean, unable to interpret input"
        )]))
    );
    assert_switch(&serde_json::json!({"enabled": 1.0}), true);
    let integral_float = decode(&serde_json::json!({"enabled": 2.0}), BlockUnpriced);
    assert_eq!(
        integral_float,
        Err(DecodeError::Validation(vec![issue(
            "bool_parsing",
            &["body", "enabled"],
            "Input should be a valid boolean, unable to interpret input"
        )]))
    );
}

fn assert_fractional_and_huge_numbers_are_type_errors() {
    let fractional = decode(&serde_json::json!({"enabled": 1.5}), BlockUnpriced);
    assert_eq!(
        fractional,
        Err(DecodeError::Validation(vec![issue(
            "bool_type",
            &["body", "enabled"],
            "Input should be a valid boolean"
        )])),
        "a fractional number is a type error to Pydantic, not an unparsable boolean"
    );
    let huge =
        decode_cost_management_body(br#"{"enabled": 1000000000000000000000}"#, BlockUnpriced);
    assert_eq!(
        huge,
        Err(DecodeError::Validation(vec![issue(
            "bool_type",
            &["body", "enabled"],
            "Input should be a valid boolean"
        )])),
        "an integer beyond i64 never reaches Pydantic's integer branch"
    );
}

#[test]
fn non_object_bodies_report_the_dict_type() {
    assert_dict_type(&serde_json::json!([]));
    assert_dict_type(&serde_json::json!("x"));
    assert_dict_type(&serde_json::json!(1));
}
