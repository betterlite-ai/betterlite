use betterlite_models::catalog::ModelCatalog;
use rust_decimal::Decimal;

use super::wire::JevSystemOneResponse;

// jev_classifier_cost: usage priced from litellm.model_cost["typesafe/{response.model or configured model}"]
#[must_use]
pub fn jev_classifier_cost(
    response: &JevSystemOneResponse,
    configured_model: &str,
    catalog: &ModelCatalog,
) -> Option<Decimal> {
    let usage = response.usage.as_ref()?;
    let model = response.model.as_deref().unwrap_or(configured_model);
    let key = format!("typesafe/{model}");
    let canonical = catalog.lookup.get(key.as_str())?;
    let entry = catalog.entries.get(canonical.as_ref())?;
    let prices = &entry.prices.values;
    let input = Decimal::from(usage.input_tokens)
        .checked_mul(prices.input.input_token.unwrap_or(Decimal::ZERO))?;
    let output = Decimal::from(usage.output_tokens)
        .checked_mul(prices.output.output_token.unwrap_or(Decimal::ZERO))?;
    input.checked_add(output)
}
