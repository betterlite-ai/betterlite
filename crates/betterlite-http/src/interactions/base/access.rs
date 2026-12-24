use std::future::Future;
use std::pin::Pin;

use secrecy::SecretString;

use crate::interactions::base::{ErrorClasses, Params};

#[derive(Clone, Debug)]
pub struct ProviderAccess {
    pub token: SecretString,
    pub project: String,
}

pub type AccessFuture<'call, Error> =
    Pin<Box<dyn Future<Output = Result<Option<ProviderAccess>, Error>> + Send + 'call>>;

// the async transports await access and the blocking ones call access_blocking, the pair HttpExchange uses
pub trait InteractionAccess: ErrorClasses {
    fn access<'call>(
        &'call self,
        litellm_params: &'call Params,
    ) -> AccessFuture<'call, Self::Error>;

    fn access_blocking(
        &self,
        litellm_params: &Params,
    ) -> Result<Option<ProviderAccess>, Self::Error>;
}
