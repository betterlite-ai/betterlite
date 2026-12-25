use betterlite_models::price_fields::decimal_lexeme::DecimalLexemeError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum PolicyError {
    #[error("betterlite has no executable adapter for the {0} provider")]
    UnavailableAdapter(String),
    #[error("the provider price does not parse as an exact decimal: {0}")]
    InvalidPrice(#[source] DecimalLexemeError),
    #[error("provider price arithmetic overflowed")]
    Overflow,
}
