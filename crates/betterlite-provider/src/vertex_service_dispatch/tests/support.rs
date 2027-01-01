use std::collections::VecDeque;
use std::future::{Future, ready};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_vertex::cache_lookup::transport::CacheTransport;
use betterlite_vertex::credential_sources::sdk::CredentialClock;
use betterlite_vertex::provider_metadata::timestamp::LocalTimeContext;
use betterlite_vertex::token_cache::CredentialCache;
use betterlite_vertex::token_cache::error::CredentialCacheError;
use betterlite_vertex::token_cache::executor::{CredentialExecutor, LoadedCredential};
use betterlite_vertex::token_cache::record::CredentialSnapshot;
use betterlite_vertex::token_cache::state::TokenState;
use betterlite_vertex::vertex_batch_create::error::VertexBatchCreateError;
use betterlite_vertex::vertex_batch_create::fetch::ProtectedGet;
use http::Method;
use http::header::{AUTHORIZATION, HeaderMap};
use jiff::tz::TimeZone;
use secrecy::{ExposeSecret as _, SecretString};

use crate::vertex_service_dispatch::Services;
use betterlite_vertex::gemini_media::gcs_metadata::{GcsTransport, MetadataFuture};
impl GcsTransport for Scripted {
    fn get(&self, request: OutboundRequest) -> MetadataFuture<'_> {
        Box::pin(self.send(request))
    }
}

#[derive(Clone, Debug)]
pub(super) struct Recorded {
    pub(super) method: Method,
    pub(super) url: String,
    pub(super) query: Vec<(String, String)>,
    pub(super) authorization: String,
    pub(super) sensitive: bool,
    pub(super) billing: Option<String>,
    pub(super) body: Vec<u8>,
    pub(super) deadline: Duration,
    // true when the call went through the SSRF-checked GET rather than the pooled client
    pub(super) protected: bool,
}

pub(super) struct Scripted {
    replies: Mutex<VecDeque<UpstreamResponse>>,
    seen: Mutex<Vec<Recorded>>,
}

impl Scripted {
    pub(super) fn seen(&self) -> Vec<Recorded> {
        self.seen.lock().unwrap().clone()
    }

    fn answer(&self, call: Recorded) -> UpstreamResponse {
        self.seen.lock().unwrap().push(call);
        self.replies.lock().unwrap().pop_front().unwrap()
    }
}

fn bearer(headers: &HeaderMap) -> (String, bool) {
    headers.get(AUTHORIZATION).map_or_else(
        || (String::new(), false),
        |value| (value.to_str().unwrap().to_owned(), value.is_sensitive()),
    )
}

impl CacheTransport for Scripted {
    fn send(
        &self,
        request: OutboundRequest,
    ) -> impl Future<Output = Result<UpstreamResponse, TransportError>> + Send {
        let body = if let RequestBody::Json(bytes) | RequestBody::Bytes { data: bytes, .. } =
            request.body
        {
            bytes
        } else {
            Vec::new()
        };
        let (authorization, sensitive) = bearer(&request.headers);
        let reply = self.answer(Recorded {
            billing: request
                .headers
                .get("x-goog-user-project")
                .map(|value| value.to_str().unwrap().to_owned()),
            method: request.method,
            url: request.url.to_string(),
            query: request.query,
            authorization,
            sensitive,
            body,
            deadline: request.deadline,
            protected: false,
        });
        ready(Ok(reply))
    }
}

impl ProtectedGet for Scripted {
    fn get(
        &self,
        url: &str,
        headers: &HeaderMap,
        deadline: Duration,
    ) -> impl Future<Output = Result<UpstreamResponse, VertexBatchCreateError>> + Send {
        let (authorization, sensitive) = bearer(headers);
        let reply = self.answer(Recorded {
            billing: None,
            method: Method::GET,
            url: url.to_owned(),
            query: Vec::new(),
            authorization,
            sensitive,
            body: Vec::new(),
            deadline,
            protected: true,
        });
        ready(Ok(reply))
    }
}

struct FixedClock;

impl CredentialClock for FixedClock {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH
    }
}

// mints tok-<credential text> and records which credential and project each load asked for
#[derive(Default)]
pub(super) struct TokenPerCredential {
    loads: Mutex<Vec<(String, Option<String>)>>,
}

impl TokenPerCredential {
    pub(super) fn loads(&self) -> Vec<(String, Option<String>)> {
        self.loads.lock().unwrap().clone()
    }
}

impl CredentialExecutor for TokenPerCredential {
    fn load<'borrow>(
        &'borrow self,
        credentials: Option<&'borrow ConfiguredCredentials>,
        project: Option<&'borrow str>,
    ) -> Pin<
        Box<dyn Future<Output = Result<LoadedCredential, CredentialCacheError>> + Send + 'borrow>,
    > {
        let name = if let Some(ConfiguredCredentials::Text(text)) = credentials {
            text.expose_secret().to_owned()
        } else {
            String::new()
        };
        let owned_project = project.map(str::to_owned);
        self.loads
            .lock()
            .unwrap()
            .push((name.clone(), owned_project.clone()));
        let credential = Arc::new(CredentialSnapshot {
            token: Some(SecretString::from(format!("tok-{name}"))),
            state: Some(TokenState::Fresh),
            expires_at: None,
            expired: None,
            valid: None,
            quota_project_id: None,
            project_id: owned_project.clone(),
        });
        Box::pin(ready(Ok(LoadedCredential {
            credential: Some(credential),
            project: owned_project,
        })))
    }

    fn refresh<'borrow>(
        &'borrow self,
        _credential: &'borrow CredentialSnapshot,
    ) -> Pin<
        Box<dyn Future<Output = Result<CredentialSnapshot, CredentialCacheError>> + Send + 'borrow>,
    > {
        Box::pin(ready(Err(CredentialCacheError::MissingToken)))
    }
}

// one test's transport, token executor and cache, and the zone the timestamps render in
pub(super) struct Fixture {
    pub(super) transport: Scripted,
    pub(super) executor: Arc<TokenPerCredential>,
    pub(super) credentials: CredentialCache,
    local: LocalTimeContext,
}

impl Fixture {
    pub(super) fn new(replies: &[(u16, &str)]) -> Self {
        let scripted = replies
            .iter()
            .map(|&(status, body)| UpstreamResponse {
                status,
                headers: HeaderMap::new(),
                body: body.as_bytes().to_vec(),
            })
            .collect();
        let executor = Arc::new(TokenPerCredential::default());
        let handle = Arc::clone(&executor);
        let shared: Arc<dyn CredentialExecutor> = handle;
        Self {
            transport: Scripted {
                replies: Mutex::new(scripted),
                seen: Mutex::new(Vec::new()),
            },
            executor,
            credentials: CredentialCache::new(Arc::new(FixedClock), shared),
            local: LocalTimeContext {
                zone: TimeZone::UTC,
            },
        }
    }

    pub(super) const fn services(&self) -> Services<'_, Scripted, Scripted> {
        Services {
            transport: &self.transport,
            fetcher: &self.transport,
            credentials: &self.credentials,
            local: &self.local,
        }
    }
}
