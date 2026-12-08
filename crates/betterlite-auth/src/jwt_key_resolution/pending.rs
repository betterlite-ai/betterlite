// AUTO_REGISTER caches this for a JWT that resolved to a proxy admin, so a later request skips the mapping lookup.
pub const ADMIN_SENTINEL: &str = "__JWT_PROXY_ADMIN__";

// A claim with no mapping caches this, so a repeated request answers the no-match policy without a query.
pub const NO_MAPPING_SENTINEL: &str = "__NO_MAPPING__";

// _PendingAutoRegister: the claim whose mapping the caller creates once JWT policy has validated the identity.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingAutoRegister {
    pub claim_field: String,
    pub claim_value: String,
    pub cache_key: String,
    pub jwt_issuer: Option<String>,
}
