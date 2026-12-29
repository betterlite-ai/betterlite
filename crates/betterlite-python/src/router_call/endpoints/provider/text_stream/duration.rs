use betterlite_models::billed_tokens::custom::{CustomTokenUsage, custom_cost};
use betterlite_models::price_fields::values::PricingValues;
use betterlite_streaming::streamed_response_assembly::cost::CostError;
use rust_decimal::Decimal;
use std::time::Duration;

pub(super) fn price(prices: &PricingValues) -> Option<Decimal> {
    if [prices.input.input_token, prices.output.output_token]
        .into_iter()
        .flatten()
        .any(|rate| rate > Decimal::ZERO)
    {
        return None;
    }
    prices
        .other
        .per_second
        .or(prices.input.input_second)
        .or(prices.output.output_second)
}

pub(super) fn cost(rate: Decimal, elapsed: Duration) -> Result<Option<Decimal>, CostError> {
    // Even Duration::MAX fits in Decimal at microsecond precision.
    let ms = Decimal::from(elapsed.as_micros()).checked_div(Decimal::from(1_000_u32));
    custom_cost(CustomTokenUsage::default(), None, Some(rate), ms)
        .map(|cost| cost.map(|(_input, output)| output))
        .map_err(|error| CostError {
            message: error.to_string(),
        })
}

#[cfg(test)]
mod tests {
    use super::{Decimal, Duration, cost};

    #[test]
    fn uses_fractional_milliseconds() {
        let elapsed = Duration::new(1, 250_500_000);
        let price = cost(Decimal::from(2_u8), elapsed).unwrap();
        assert_eq!(price, Some(Decimal::new(2501, 3)));
    }
}
