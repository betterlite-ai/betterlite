use std::collections::BTreeMap;

use betterlite_models::identity::provider_id::ProviderId;
use rust_decimal::Decimal;

use super::decode::MarginAmount;

const FIXED_AMOUNT: &str = "fixed_amount";
const GLOBAL: &str = "global";
const PERCENTAGE: &str = "percentage";

#[derive(Debug, PartialEq, Eq)]
pub enum ValidationFailure {
    InvalidProviders {
        providers: Vec<String>,
        global_allowed: bool,
    },
    DiscountRange {
        provider: String,
    },
    MarginPercentageRange {
        provider: String,
    },
    FixedAmountNegative {
        provider: String,
    },
    EmptyMargin {
        provider: String,
    },
}

pub fn validate_discount(amounts: &BTreeMap<String, Decimal>) -> Result<(), ValidationFailure> {
    let invalid: Vec<String> = amounts
        .keys()
        .filter(|provider| provider.as_str().parse::<ProviderId>().is_err())
        .cloned()
        .collect();
    if !invalid.is_empty() {
        return Err(ValidationFailure::InvalidProviders {
            providers: invalid,
            global_allowed: false,
        });
    }
    for (provider, amount) in amounts {
        if *amount < Decimal::ZERO || *amount > Decimal::ONE {
            return Err(ValidationFailure::DiscountRange {
                provider: provider.clone(),
            });
        }
    }
    Ok(())
}

pub fn validate_margin(amounts: &BTreeMap<String, MarginAmount>) -> Result<(), ValidationFailure> {
    let invalid: Vec<String> = amounts
        .keys()
        .filter(|provider| {
            provider.as_str() != GLOBAL && provider.as_str().parse::<ProviderId>().is_err()
        })
        .cloned()
        .collect();
    if !invalid.is_empty() {
        return Err(ValidationFailure::InvalidProviders {
            providers: invalid,
            global_allowed: true,
        });
    }
    for (provider, amount) in amounts {
        match amount {
            MarginAmount::Percentage(percentage) => percentage_range(provider, *percentage)?,
            MarginAmount::Fields(fields) => fields_range(provider, fields)?,
        }
    }
    Ok(())
}

fn percentage_range(provider: &str, percentage: Decimal) -> Result<(), ValidationFailure> {
    if !(Decimal::ZERO..=Decimal::TEN).contains(&percentage) {
        return Err(ValidationFailure::MarginPercentageRange {
            provider: provider.to_owned(),
        });
    }
    Ok(())
}

fn fields_range(
    provider: &str,
    fields: &BTreeMap<String, Decimal>,
) -> Result<(), ValidationFailure> {
    if fields.is_empty() {
        return Err(ValidationFailure::EmptyMargin {
            provider: provider.to_owned(),
        });
    }
    if let Some(percentage) = fields.get(PERCENTAGE) {
        percentage_range(provider, *percentage)?;
    }
    if let Some(fixed_amount) = fields.get(FIXED_AMOUNT) {
        if *fixed_amount < Decimal::ZERO {
            return Err(ValidationFailure::FixedAmountNegative {
                provider: provider.to_owned(),
            });
        }
    }
    Ok(())
}
