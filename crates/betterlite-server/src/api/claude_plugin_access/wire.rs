use secrecy::SecretString;

use crate::model_query::read_query;

#[derive(Clone, Debug, Default)]
pub(crate) struct MarketplaceQuery {
    // get_marketplace's key: str | None = None
    pub(crate) key: Option<SecretString>,
}

// the key parameter is a repeated scalar Starlette resolves to its last value
pub(crate) fn decode(raw_query: Option<&str>) -> MarketplaceQuery {
    // with no flag names read_query cannot reject a query, so its error reads as no parameters
    let (values, []) = read_query::<0>(raw_query, []).unwrap_or_default();
    MarketplaceQuery {
        key: values.get("key").cloned().map(SecretString::from),
    }
}
