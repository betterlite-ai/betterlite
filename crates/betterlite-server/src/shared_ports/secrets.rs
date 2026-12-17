pub mod azure;

use std::collections::BTreeMap;
use std::fmt::Display;
use std::future::Future;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::{ProxiedClient, base_builder};
use betterlite_secret_managers::oidc::http_timeouts::OidcHttpTimeouts;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::ports::{
    OidcClock, OidcHttp, OidcHttpError, OidcRequest, OidcResponse, OidcTokenCache,
};
use http::Method;
use http::header::{HeaderMap, HeaderName, HeaderValue};
use tokio::runtime::{Builder, Handle};
use tokio::task::block_in_place;
use url::Url;

use self::azure::ProductionAzureTokens;

// B8500's lookup during config load: the secret manager client is B8590's, the clock and providers are the process's
#[must_use]
pub fn production_secret_lookup(environment: &BTreeMap<String, String>) -> SecretLookup {
    SecretLookup {
        manager: Arc::default(),
        oidc_http: Arc::new(OidcHttpClient {
            environment: environment.clone(),
        }),
        azure_tokens: Arc::new(ProductionAzureTokens {
            environment: environment.clone(),
        }),
        clock: Arc::new(SystemOidcClock),
        oidc_cache: OidcTokenCache::default(),
    }
}

pub struct SystemOidcClock;

impl OidcClock for SystemOidcClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn unix_seconds(&self) -> i64 {
        let elapsed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        i64::try_from(elapsed).unwrap_or(i64::MAX)
    }
}

// _get_oidc_http_handler's client: a sync GET so the config loader can call it, with B4411's 600 s read and 5 s connect
pub struct OidcHttpClient {
    pub environment: BTreeMap<String, String>,
}

impl OidcHttp for OidcHttpClient {
    fn get(&self, request: OidcRequest) -> Result<OidcResponse, OidcHttpError> {
        let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &self.environment)
            .map_err(request_error)?;
        let limits = transport_limits(request.timeouts);
        let client = ProxiedClient::build(base_builder().http1_only(), &Arc::new(policy), limits)
            .map_err(request_error)?;
        let url = Url::parse(&request.url).map_err(request_error)?;
        let outbound = OutboundRequest {
            method: Method::GET,
            url,
            query: request.query,
            headers: header_map(&request.headers)?,
            body: RequestBody::Empty,
            deadline: request.timeouts.read,
        };
        let outcome = drive(client.send_buffered(outbound))?;
        let response = outcome.map_err(request_error)?;
        Ok(OidcResponse {
            status: response.status,
            body: response.body,
        })
    }
}

// a blocking call straight on a worker stalls every connection on it, so the request runs off the async threads
fn drive<F>(future: F) -> Result<F::Output, OidcHttpError>
where
    F: Future,
{
    match Handle::try_current() {
        Ok(handle) => Ok(block_in_place(|| handle.block_on(future))),
        Err(_outside) => {
            let runtime = Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(request_error)?;
            Ok(runtime.block_on(future))
        }
    }
}

fn header_map(headers: &[(String, String)]) -> Result<HeaderMap, OidcHttpError> {
    let mut map = HeaderMap::new();
    for (raw_name, raw_value) in headers {
        let name = HeaderName::from_bytes(raw_name.as_bytes()).map_err(request_error)?;
        let value = HeaderValue::from_str(raw_value).map_err(request_error)?;
        map.insert(name, value);
    }
    Ok(map)
}

fn request_error<E>(error: E) -> OidcHttpError
where
    E: Display,
{
    OidcHttpError::Request {
        message: error.to_string(),
    }
}

pub(crate) const fn transport_limits(timeouts: OidcHttpTimeouts) -> TransportLimits {
    TransportLimits {
        connect_timeout: timeouts.connect,
        read_timeout: timeouts.read,
        ..TransportLimits::DEFAULT
    }
}
