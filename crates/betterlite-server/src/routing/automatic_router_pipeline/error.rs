use betterlite_error::proxy_exception::ProxyException;

// why a call's cache-aware routing sources could not be gathered, so the classified model stands
#[derive(Debug, thiserror::Error)]
pub enum CacheHostError {
    #[error("the prompt cache pricing service is unavailable")]
    Pricing,
    #[error("the caller's model access rule could not be built")]
    Access(#[source] Box<ProxyException>),
}
