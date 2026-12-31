use std::future::ready;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use secrecy::SecretString;

use super::ports::{
    AzureOidcError, AzureOidcTokens, OidcClock, OidcHttp, OidcHttpError, OidcRequest, OidcResponse,
};
use crate::secret_contracts::SecretFuture;

// the ports of a lookup that reads the environment only: an oidc/ name fails and no token is ever fetched or cached
pub(super) struct NoOidcSources;

impl OidcHttp for NoOidcSources {
    fn get(&self, _request: OidcRequest) -> SecretFuture<'_, OidcResponse, OidcHttpError> {
        Box::pin(ready(Err(OidcHttpError::Request {
            message: "this secret lookup has no OIDC provider".to_owned(),
        })))
    }
}

impl AzureOidcTokens for NoOidcSources {
    fn token<'borrowed>(
        &'borrowed self,
        _scope: &'borrowed str,
    ) -> SecretFuture<'borrowed, Option<SecretString>, AzureOidcError> {
        Box::pin(ready(Ok(None)))
    }
}

impl OidcClock for NoOidcSources {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn unix_seconds(&self) -> i64 {
        let elapsed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs());
        i64::try_from(elapsed).unwrap_or(i64::MAX)
    }
}
