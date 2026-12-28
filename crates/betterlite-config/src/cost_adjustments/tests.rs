#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;
use rust_decimal::Decimal;

use crate::cost_adjustments::{
    AdjustmentEntry, AdjustmentKind, MarginFieldEntry, STORE_MODEL_IN_DB, parse_stored_adjustments,
};
use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::settings::JsonValue;

#[test]
fn loads_cost_adjustments() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(
        "litellm_settings:\n  cost_discount_config:\n    vertex_ai: 0.2\n  cost_margin_config:\n    vertex_ai: null\n    global: {percentage: '0.1', fixed_amount: 0.01}\n",
    )
    .unwrap();
    let settings = &config.sections.cost_adjustments;
    assert_eq!(
        settings.cost_discount_config["vertex_ai"],
        AdjustmentEntry::Percent(Decimal::new(2, 1))
    );
    assert_eq!(
        settings.cost_margin_config["vertex_ai"],
        AdjustmentEntry::Unsupported,
        "a null provider entry stays an explicit unapplied entry instead of falling through to global"
    );
    assert_eq!(
        settings.cost_margin_config["global"],
        AdjustmentEntry::Split {
            percentage: MarginFieldEntry::Number(Decimal::new(1, 1)),
            fixed_amount: MarginFieldEntry::Number(Decimal::new(1, 2)),
        }
    );
    let defaults = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("")
    .unwrap();
    let default_settings = &defaults.sections.cost_adjustments;
    assert!(default_settings.cost_discount_config.is_empty());
    assert!(default_settings.cost_margin_config.is_empty());
}

#[test]
fn loader_keeps_an_integer_fixed_amount_exact_past_f64_range() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(
        "litellm_settings:\n  cost_margin_config:\n    global: {fixed_amount: 9007199254740993}\n",
    )
    .unwrap();
    let settings = &config.sections.cost_adjustments;
    assert_eq!(
        settings.cost_margin_config["global"],
        AdjustmentEntry::Split {
            percentage: MarginFieldEntry::Absent,
            fixed_amount: MarginFieldEntry::Number(
                Decimal::from_str_exact("9007199254740993").unwrap()
            ),
        },
        "an integer lexeme has no decimal point, so the loader keeps every digit past f64's 2^53 bound",
    );
}

#[test]
fn loader_keeps_quoted_text_exact_instead_of_rounding_a_float_lexeme() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(
        "litellm_settings:\n  cost_margin_config:\n    global: {fixed_amount: '9007199254740993.0'}\n",
    )
    .unwrap();
    let settings = &config.sections.cost_adjustments;
    assert_eq!(
        settings.cost_margin_config["global"],
        AdjustmentEntry::Split {
            percentage: MarginFieldEntry::Absent,
            fixed_amount: MarginFieldEntry::Number(
                Decimal::from_str_exact("9007199254740993").unwrap()
            ),
        },
        "a quoted lexeme parses to the same exact decimal as the unquoted integer, with no rounding through f64",
    );
}

#[rstest]
#[case::text("a", "\"0.2\"")]
#[case::list("b", "[1]")]
#[case::object("c", "{x: 1}")]
#[case::boolean("d", "true")]
fn discount_text_list_and_object_entries_are_unsupported_instead_of_crashing(
    #[case] provider: &str,
    #[case] value: &str,
) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!(
        "litellm_settings:\n  cost_discount_config:\n    {provider}: {value}\n"
    ))
    .unwrap();
    let settings = &config.sections.cost_adjustments;
    assert_eq!(
        settings.cost_discount_config[provider],
        AdjustmentEntry::Unsupported
    );
}

#[test]
fn margin_scalar_text_and_boolean_do_not_become_a_percentage() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("litellm_settings:\n  cost_margin_config:\n    a: \"0.5\"\n    b: true\n")
    .unwrap();
    let settings = &config.sections.cost_adjustments;
    assert_eq!(
        settings.cost_margin_config["a"],
        AdjustmentEntry::Unsupported
    );
    assert_eq!(
        settings.cost_margin_config["b"],
        AdjustmentEntry::Unsupported
    );
}

#[test]
fn margin_object_field_ignores_a_boolean_value_and_unrelated_keys() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("litellm_settings:\n  cost_margin_config:\n    global: {percentage: true, ignored: 99}\n")
    .unwrap();
    let settings = &config.sections.cost_adjustments;
    assert_eq!(
        settings.cost_margin_config["global"],
        AdjustmentEntry::Split {
            percentage: MarginFieldEntry::Absent,
            fixed_amount: MarginFieldEntry::Absent,
        }
    );
}

#[test]
fn margin_object_field_trims_whitespace_before_converting() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("litellm_settings:\n  cost_margin_config:\n    global: {percentage: ' 0.25 '}\n")
    .unwrap();
    let settings = &config.sections.cost_adjustments;
    assert_eq!(
        settings.cost_margin_config["global"],
        AdjustmentEntry::Split {
            percentage: MarginFieldEntry::Number(Decimal::new(25, 2)),
            fixed_amount: MarginFieldEntry::Absent,
        }
    );
}

#[rstest]
#[case::non_numeric_text(
    "percentage: \"not-a-number\"",
    "litellm_settings.cost_margin_config.global.percentage"
)]
#[case::overflowing_text(
    "fixed_amount: \"1e40\"",
    "litellm_settings.cost_margin_config.global.fixed_amount"
)]
#[case::null_value(
    "fixed_amount: null",
    "litellm_settings.cost_margin_config.global.fixed_amount"
)]
#[case::list_value(
    "percentage: [1]",
    "litellm_settings.cost_margin_config.global.percentage"
)]
#[case::nested_object_value(
    "percentage: {x: 1}",
    "litellm_settings.cost_margin_config.global.percentage"
)]
fn margin_object_field_rejects_a_value_that_cannot_convert_to_a_number(
    #[case] field: &str,
    #[case] expected_path: &str,
) {
    let error = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!(
        "litellm_settings:\n  cost_margin_config:\n    global: {{{field}}}\n"
    ))
    .unwrap_err();
    let ConfigError::Unsupported { paths } = error else {
        panic!("expected ConfigError::Unsupported, got {error:?}");
    };
    assert_eq!(
        paths,
        vec![expected_path.to_owned()],
        "a value that cannot convert to a number fails to load instead of defaulting to zero"
    );
}

#[test]
fn discount_scalar_number_fails_to_load_when_the_lexeme_overflows_decimal() {
    let error = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("litellm_settings:\n  cost_discount_config:\n    vertex_ai: 1e40\n")
    .unwrap_err();
    let ConfigError::Unsupported { paths } = error else {
        panic!("expected ConfigError::Unsupported, got {error:?}");
    };
    assert_eq!(
        paths,
        vec!["litellm_settings.cost_discount_config.vertex_ai".to_owned()]
    );
}

#[test]
fn margin_scalar_number_fails_to_load_when_the_lexeme_overflows_decimal() {
    let error = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("litellm_settings:\n  cost_margin_config:\n    global: 1e40\n")
    .unwrap_err();
    let ConfigError::Unsupported { paths } = error else {
        panic!("expected ConfigError::Unsupported, got {error:?}");
    };
    assert_eq!(
        paths,
        vec!["litellm_settings.cost_margin_config.global".to_owned()]
    );
}

#[test]
fn loads_cost_management_switches() {
    let stored = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  store_model_in_db: true\n")
    .unwrap();
    assert!(stored.sections.cost_adjustments.store_model_in_db);

    let environment = BTreeMap::from([(STORE_MODEL_IN_DB.to_owned(), "True".to_owned())]);
    let from_env = ConfigLoader {
        lookup: environment,
    }
    .load("general_settings:\n  store_model_in_db: false\n")
    .unwrap();
    assert!(
        from_env.sections.cost_adjustments.store_model_in_db,
        "STORE_MODEL_IN_DB enables storage even when the setting says false"
    );

    let nulled = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  store_model_in_db: null\n")
    .unwrap();
    assert!(!nulled.sections.cost_adjustments.store_model_in_db);

    let switch = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("litellm_settings:\n  block_requests_for_models_without_pricing: true\n")
    .unwrap();
    assert!(switch.sections.auth_common_checks.block_unpriced);
}

#[test]
fn loads_cost_management_switches_from_references() {
    let reference = BTreeMap::from([(STORE_MODEL_IN_DB.to_owned(), "true".to_owned())]);
    let referenced = ConfigLoader { lookup: reference }
        .load("general_settings:\n  store_model_in_db: os.environ/STORE_MODEL_IN_DB\n")
        .unwrap();
    assert!(referenced.sections.cost_adjustments.store_model_in_db);

    let disabled_reference = BTreeMap::from([(STORE_MODEL_IN_DB.to_owned(), "False".to_owned())]);
    let disabled = ConfigLoader {
        lookup: disabled_reference,
    }
    .load("general_settings:\n  store_model_in_db: os.environ/STORE_MODEL_IN_DB\n")
    .unwrap();
    assert!(!disabled.sections.cost_adjustments.store_model_in_db);

    let named_reference = BTreeMap::from([("ENABLE_CONFIG_STORAGE".to_owned(), "true".to_owned())]);
    let from_named_reference = ConfigLoader {
        lookup: named_reference,
    }
    .load("general_settings:\n  store_model_in_db: os.environ/ENABLE_CONFIG_STORAGE\n")
    .unwrap();
    assert!(
        from_named_reference
            .sections
            .cost_adjustments
            .store_model_in_db,
        "a reference turns storage on from the variable it names, with STORE_MODEL_IN_DB unset"
    );
}

fn stored(text: &str) -> JsonValue {
    serde_json::from_str(text).unwrap()
}

#[test]
fn a_stored_map_reads_like_the_config_map() {
    let discount = parse_stored_adjustments(
        AdjustmentKind::Discount,
        &stored(r#"{"openai": 0.25, "anthropic": {"percentage": 0.1}}"#),
    )
    .unwrap();
    assert_eq!(
        discount,
        BTreeMap::from([
            ("anthropic".to_owned(), AdjustmentEntry::Unsupported),
            (
                "openai".to_owned(),
                AdjustmentEntry::Percent(Decimal::new(25, 2))
            ),
        ]),
        "a discount takes only a bare number per provider"
    );
    let margin = parse_stored_adjustments(
        AdjustmentKind::Margin,
        &stored(r#"{"global": {"percentage": 0.1, "fixed_amount": "0.01"}}"#),
    )
    .unwrap();
    assert_eq!(
        margin,
        BTreeMap::from([(
            "global".to_owned(),
            AdjustmentEntry::Split {
                percentage: MarginFieldEntry::Number(Decimal::new(1, 1)),
                fixed_amount: MarginFieldEntry::Number(Decimal::new(1, 2)),
            }
        )])
    );
}

#[test]
fn a_stored_margin_field_of_another_type_names_its_path() {
    let refused = parse_stored_adjustments(
        AdjustmentKind::Margin,
        &stored(r#"{"openai": {"percentage": []}}"#),
    );
    assert!(matches!(
        refused,
        Err(ConfigError::Unsupported { paths }) if paths == ["litellm_settings.cost_margin_config.openai.percentage"]
    ));
}

#[rstest]
#[case::discount(AdjustmentKind::Discount)]
#[case::margin(AdjustmentKind::Margin)]
fn a_stored_null_turns_the_adjustment_off(#[case] kind: AdjustmentKind) {
    assert_eq!(
        parse_stored_adjustments(kind, &JsonValue::Null).unwrap(),
        BTreeMap::new()
    );
}

#[rstest]
#[case::discount(AdjustmentKind::Discount, "litellm_settings.cost_discount_config")]
#[case::margin(AdjustmentKind::Margin, "litellm_settings.cost_margin_config")]
fn a_stored_value_that_is_not_a_map_names_its_key(
    #[case] kind: AdjustmentKind,
    #[case] expected: &str,
) {
    let error = parse_stored_adjustments(kind, &stored(r#"["openai"]"#)).unwrap_err();
    assert!(matches!(
        error,
        ConfigError::InvalidScalar { path, .. } if path == expected
    ));
}
