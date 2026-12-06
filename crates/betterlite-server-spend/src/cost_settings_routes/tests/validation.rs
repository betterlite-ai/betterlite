use std::collections::BTreeMap;

use rust_decimal::Decimal;

use crate::cost_settings_routes::decode::MarginAmount;
use crate::cost_settings_routes::validate::ValidationFailure;
use crate::cost_settings_routes::validate::validate_discount;
use crate::cost_settings_routes::validate::validate_margin;

fn decimal(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn discounts(entries: &[(&str, &str)]) -> BTreeMap<String, Decimal> {
    let mut map = BTreeMap::new();
    for (provider, amount) in entries {
        map.insert((*provider).to_owned(), decimal(amount));
    }
    map
}

#[test]
fn discount_accepts_known_providers_and_the_closed_range() {
    let amounts = discounts(&[("openai", "0"), ("anthropic", "1"), ("vertex_ai", "0.5")]);
    assert_eq!(validate_discount(&amounts), Ok(()));
}

#[test]
fn discount_rejects_unknown_providers_before_amounts() {
    let amounts = discounts(&[("global", "2"), ("not-a-provider", "0.5")]);
    assert_eq!(
        validate_discount(&amounts),
        Err(ValidationFailure::InvalidProviders {
            providers: vec!["global".to_owned(), "not-a-provider".to_owned()],
            global_allowed: false,
        })
    );
}

#[test]
fn discount_rejects_amounts_outside_the_closed_range() {
    let low = discounts(&[("openai", "-0.01")]);
    assert_eq!(
        validate_discount(&low),
        Err(ValidationFailure::DiscountRange {
            provider: "openai".to_owned(),
        })
    );
    let high = discounts(&[("openai", "1.01")]);
    assert_eq!(
        validate_discount(&high),
        Err(ValidationFailure::DiscountRange {
            provider: "openai".to_owned(),
        })
    );
}

#[test]
fn margin_allows_global_and_checks_both_scalar_bounds() {
    let valid = BTreeMap::from([
        ("global".to_owned(), MarginAmount::Percentage(Decimal::ZERO)),
        ("openai".to_owned(), MarginAmount::Percentage(Decimal::TEN)),
    ]);
    assert_eq!(validate_margin(&valid), Ok(()));
    let high = BTreeMap::from([(
        "openai".to_owned(),
        MarginAmount::Percentage(decimal("10.01")),
    )]);
    assert_eq!(
        validate_margin(&high),
        Err(ValidationFailure::MarginPercentageRange {
            provider: "openai".to_owned(),
        })
    );
    let low = BTreeMap::from([(
        "openai".to_owned(),
        MarginAmount::Percentage(decimal("-0.01")),
    )]);
    assert_eq!(
        validate_margin(&low),
        Err(ValidationFailure::MarginPercentageRange {
            provider: "openai".to_owned(),
        })
    );
}

#[test]
fn margin_rejects_unknown_providers_but_keeps_global() {
    let amounts = BTreeMap::from([
        ("global".to_owned(), MarginAmount::Percentage(Decimal::ONE)),
        ("nope".to_owned(), MarginAmount::Percentage(Decimal::ONE)),
    ]);
    assert_eq!(
        validate_margin(&amounts),
        Err(ValidationFailure::InvalidProviders {
            providers: vec!["nope".to_owned()],
            global_allowed: true,
        })
    );
}

#[test]
fn margin_checks_object_fields_and_their_priority() {
    assert_empty_and_negative_fields_are_rejected();
    assert_percentage_checks_come_before_fixed_amount();
}

fn assert_empty_and_negative_fields_are_rejected() {
    let empty = BTreeMap::from([("openai".to_owned(), MarginAmount::Fields(BTreeMap::new()))]);
    assert_eq!(
        validate_margin(&empty),
        Err(ValidationFailure::EmptyMargin {
            provider: "openai".to_owned(),
        })
    );
    let negative = BTreeMap::from([(
        "openai".to_owned(),
        MarginAmount::Fields(BTreeMap::from([(
            "fixed_amount".to_owned(),
            decimal("-0.01"),
        )])),
    )]);
    assert_eq!(
        validate_margin(&negative),
        Err(ValidationFailure::FixedAmountNegative {
            provider: "openai".to_owned(),
        })
    );
    let zero = BTreeMap::from([(
        "openai".to_owned(),
        MarginAmount::Fields(BTreeMap::from([("fixed_amount".to_owned(), Decimal::ZERO)])),
    )]);
    assert_eq!(
        validate_margin(&zero),
        Ok(()),
        "LiteLLM rejects only a negative fixed amount"
    );
}

fn assert_percentage_checks_come_before_fixed_amount() {
    let percentage_first = BTreeMap::from([(
        "openai".to_owned(),
        MarginAmount::Fields(BTreeMap::from([
            ("fixed_amount".to_owned(), decimal("-1")),
            ("percentage".to_owned(), decimal("11")),
        ])),
    )]);
    assert_eq!(
        validate_margin(&percentage_first),
        Err(ValidationFailure::MarginPercentageRange {
            provider: "openai".to_owned(),
        })
    );
}

#[test]
fn margin_accepts_a_nonempty_object_with_only_an_unknown_numeric_key() {
    let amounts = BTreeMap::from([(
        "openai".to_owned(),
        MarginAmount::Fields(BTreeMap::from([("mode".to_owned(), Decimal::ONE)])),
    )]);
    assert_eq!(validate_margin(&amounts), Ok(()));
}
