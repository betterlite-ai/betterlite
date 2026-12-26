use std::collections::BTreeMap;

use betterlite_config::cost_adjustments::{
    AdjustmentEntry, AdjustmentKind, parse_stored_adjustments,
};

use super::CostService;

// The two maps one charge prices with: a stored litellm_settings row replaces the configured map whole, as setattr does
pub(crate) struct Adjustments {
    pub(crate) discount: BTreeMap<String, AdjustmentEntry>,
    pub(crate) margin: BTreeMap<String, AdjustmentEntry>,
}

impl<Formulas, Client> CostService<Formulas, Client> {
    // cost_calculator reads litellm.cost_discount_config and cost_margin_config on every charge
    #[must_use]
    pub(crate) fn adjustments(&self) -> Adjustments {
        Adjustments {
            discount: self
                .overrides
                .current("cost_discount_config", &self.discount, |value| {
                    parse_stored_adjustments(AdjustmentKind::Discount, value)
                }),
            margin: self
                .overrides
                .current("cost_margin_config", &self.margin, |value| {
                    parse_stored_adjustments(AdjustmentKind::Margin, value)
                }),
        }
    }
}
