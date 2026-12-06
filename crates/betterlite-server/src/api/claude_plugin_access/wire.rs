#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct MarketplaceQuery {
    // get_marketplace's key: str | None = None
    pub(crate) key: Option<String>,
}

// Starlette keeps the last value of a repeated scalar and ignores parameters the signature lacks
pub(crate) fn decode(raw_query: Option<&str>) -> MarketplaceQuery {
    let mut query = MarketplaceQuery::default();
    for (name, value) in
        form_urlencoded::parse(raw_query.unwrap_or_default().as_bytes()).into_owned()
    {
        if name == "key" {
            query.key = Some(value);
        }
    }
    query
}
