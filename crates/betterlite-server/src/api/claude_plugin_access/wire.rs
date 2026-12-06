use secrecy::SecretString;

use crate::error_body::ModelError;
use crate::model_query::read_query;

#[derive(Clone, Debug, Default)]
pub(crate) struct MarketplaceQuery {
    // get_marketplace's key: str | None = None
    pub(crate) key: Option<SecretString>,
}

// the key parameter is a repeated scalar Starlette resolves to its last value
pub(crate) fn decode(raw_query: Option<&str>) -> Result<MarketplaceQuery, ModelError> {
    let (values, []) = read_query::<0>(raw_query, [])?;
    Ok(MarketplaceQuery {
        key: values.get("key").cloned().map(SecretString::from),
    })
}
