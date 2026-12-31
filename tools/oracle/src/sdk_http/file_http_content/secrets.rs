use std::sync::Arc;
use std::time::Instant;

use betterlite_secret_managers::secret_contracts::SecretFuture;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::ports::{
    AzureOidcError, AzureOidcTokens, OidcClock, OidcHttp, OidcHttpError, OidcRequest, OidcResponse,
    OidcTokenCache,
};
use secrecy::SecretString;

struct NoOidc;

impl OidcHttp for NoOidc {
    fn get(&self, _request: OidcRequest) -> SecretFuture<'_, OidcResponse, OidcHttpError> {
        Box::pin(async move {
            Err(OidcHttpError::Request {
                message: String::from("the oracle makes no OIDC network call"),
            })
        })
    }
}

impl AzureOidcTokens for NoOidc {
    fn token<'borrowed>(
        &'borrowed self,
        _scope: &'borrowed str,
    ) -> SecretFuture<'borrowed, Option<SecretString>, AzureOidcError> {
        Box::pin(async move {
            Err(AzureOidcError::Provider {
                message: String::from("the oracle has no Azure token provider"),
            })
        })
    }
}

impl OidcClock for NoOidc {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn unix_seconds(&self) -> i64 {
        0
    }
}

// The case env carries no OIDC or Azure identity, so the lookup resolves the key from globals and the environment alone
pub(super) fn secrets() -> SecretLookup {
    SecretLookup {
        manager: Arc::default(),
        oidc_http: Arc::new(NoOidc),
        azure_tokens: Arc::new(NoOidc),
        clock: Arc::new(NoOidc),
        oidc_cache: OidcTokenCache::default(),
    }
}
