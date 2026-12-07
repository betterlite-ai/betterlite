use rust_decimal::Decimal;
use thiserror::Error;

// _raise_if_ptu_deployment_is_priced and the zeroed-rate serialization's failures.
#[derive(Debug, Error)]
pub enum PtuPricingError {
    #[error(
        "A PTU deployment bills by reserved capacity, so {} cannot be charged on top of it. Send \
         0 or no value, or remove ptu_count and cost_per_ptu_per_hour to bill per token.",
        .priced.join(", ")
    )]
    Priced { priced: Vec<&'static str> },
    #[error("the zeroed rate {rate} is not a JSON number")]
    Rate {
        rate: Decimal,
        #[source]
        source: serde_json::Error,
    },
}
