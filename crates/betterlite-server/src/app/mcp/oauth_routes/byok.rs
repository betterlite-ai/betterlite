mod tests;

use std::sync::{Arc, Mutex, Once, PoisonError, Weak};
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse as _, Response};
use axum::{Json, Router};
use betterlite_auth::auth_invalidation::transport::PubSubTransport;
use betterlite_auth::auth_pubsub::{endpoint::RedisAuthPubSub, publish::PublishTasks};
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::mcp::table_access::store::McpTableStore;
use betterlite_db::mcp_user_credentials::store::store_user_credential;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_error::envelope::DetailBody;
use betterlite_mcp::byok_consent::store::AuthCodeStore;
use betterlite_mcp::byok_token_exchange::ports::{
    AuthCodeLookup, AuthCodeRecord, ByokCredentialSink, SinkError,
};
use betterlite_mcp::credential_contracts::byok_cache::ByokCredentialCache;
use betterlite_redis::config_sync::publish::PublishChange;
use betterlite_server_base::middleware::request_root_paths::normalize::normalize_root_paths;
use betterlite_server_mcp::mcp::oauth_protected::RequestFacts as _;
use betterlite_server_mcp::mcp::ops_scoping::ancillary::invalidate_byok;
use http::request::Parts;
use opentelemetry::{Context, context::FutureExt as _};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::{sleep, timeout};
use tokio_util::task::TaskTracker;

use super::facts::Discovery;
use crate::app::mcp::state::McpState;
use crate::health_readiness::shutdown_state::ShutdownState;
use crate::request_form::FormError;
use crate::routes::mcp_byok_consent;
use crate::routes::mcp_byok_oauth::{self, ByokOauthRoutes, RequestBaseUrl};
use crate::state::ServerState;

pub(super) fn router<S: ByokCredentialSink + 'static>(
    facts: &Discovery,
    suffix: &str,
    credentials: Option<S>,
) -> Router {
    let state = &facts.server;
    let config = &state.config;
    let prefixes = &config.sections.request_root_paths.server_root_paths;
    let codes = Arc::new(AuthCodeStore::new());
    let consent = mcp_byok_consent::routes(state, Arc::clone(&codes));
    let oauth = ByokOauthRoutes {
        codes: Codes(codes),
        credentials,
        master_key: config.general_settings.master_key.clone(),
        base_url: facts.clone(),
        root_prefixes: normalize_root_paths(prefixes),
    };
    mcp_byok_oauth::routes(Arc::new(oauth), suffix)
        .merge(consent)
        .route_layer(from_fn_with_state(Arc::new(Semaphore::new(1)), buffer_form))
}

struct Validation(Mutex<Option<OwnedSemaphorePermit>>);

// Bound slow clients before they can take the validation permit. Match request_form::read_form's limit and error.
async fn buffer_form(
    State(validation): State<Arc<Semaphore>>,
    mut request: Request,
    next: Next,
) -> Response {
    const FORM_BYTES: usize = 0x0010_0000;
    if request.method() == Method::POST {
        let body = std::mem::take(request.body_mut());
        match timeout(super::READ_TIMEOUT, to_bytes(body, FORM_BYTES)).await {
            Ok(Ok(bytes)) => *request.body_mut() = Body::from(bytes),
            Ok(Err(_)) => {
                let detail = FormError::UnreadableBody.detail();
                return (StatusCode::BAD_REQUEST, Json(DetailBody { detail })).into_response();
            }
            Err(_) => return StatusCode::REQUEST_TIMEOUT.into_response(),
        }
    }
    if request.uri().path() != mcp_byok_oauth::TOKEN_PATH {
        return next.run(request).await;
    }
    let Ok(permit) = validation.acquire_owned().await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    // Failed bindings release on return. A retained tracing context must never keep the permit alive.
    let guard = Arc::new(Validation(Mutex::new(Some(permit))));
    let context = Context::current_with_value(Arc::downgrade(&guard));
    next.run(request).with_context(context).await
}

impl RequestBaseUrl for Discovery {
    fn base_url(&self, parts: &Parts) -> String {
        self.request_base_url(parts)
    }
}

struct Codes(Arc<AuthCodeStore>);

impl AuthCodeLookup for Codes {
    fn purge_expired(&self, now: f64) {
        self.0.purge_expired(now);
    }

    fn get(&self, code: &str) -> Option<AuthCodeRecord> {
        self.0.get(code)
    }

    fn remove(&self, code: &str) {
        self.0.remove(code);
        // The exchange removes a validated code immediately before awaiting credential storage.
        Context::map_current(|context| {
            if let Some(guard) = context.get::<Weak<Validation>>().and_then(Weak::upgrade) {
                let mut permit = guard.0.lock().unwrap_or_else(PoisonError::into_inner);
                drop(permit.take());
            }
        });
    }
}

pub(super) struct Credentials {
    stores: RoutedStores,
    cipher: Arc<DbCipher>,
    publish: PublishChange<TableError>,
    cache: Arc<ByokCredentialCache>,
    peers: Arc<PubSubTransport<RedisAuthPubSub>>,
    tracker: TaskTracker,
    producers: TaskTracker,
    shutdown: Arc<ShutdownState>,
    drain: Once,
}

impl Credentials {
    pub(super) fn from_state(mcp: &McpState, state: &ServerState) -> Option<Self> {
        let credentials = &mcp.tokens.credentials;
        let stores = credentials.stores.clone()?;
        let endpoint = mcp.oauth.redis.as_ref().map(|cache| {
            Arc::new(RedisAuthPubSub {
                cache: Arc::clone(cache),
            })
        });
        Some(Self {
            stores,
            cipher: Arc::clone(&credentials.cipher),
            publish: Arc::clone(&mcp.oauth.flows.0.dcr.store.publish),
            cache: Arc::clone(&mcp.core.registry.byok_credentials),
            peers: Arc::new(PubSubTransport {
                tasks: PublishTasks::default(),
                endpoint,
            }),
            tracker: state.shared.http.tracker.clone(),
            producers: TaskTracker::new(),
            shutdown: Arc::clone(&state.shared.shutdown),
            drain: Once::new(),
        })
    }

    fn register_drain(&self) {
        if self.peers.endpoint.is_none() {
            return;
        }
        // Keep the HTTP drain open across the first publisher's admission and watcher registration.
        let _registration = self.tracker.token();
        if self.tracker.is_closed() {
            self.producers.close();
            return;
        }
        let owned = Arc::clone(&self.peers);
        let shutdown = Arc::clone(&self.shutdown);
        let tasks = self.tracker.clone();
        let producers = self.producers.clone();
        // ShutdownState exposes a flag. The HTTP tracker must also be able to drain independently.
        let _drain = self.tracker.spawn(async move {
            while !shutdown.is_shutting_down() && !tasks.is_closed() {
                sleep(Duration::from_millis(100)).await;
            }
            producers.close();
            producers.wait().await;
            owned.tasks.shutdown().await;
        });
    }
}

impl ByokCredentialSink for Credentials {
    async fn store_credential(
        &self,
        user_id: &str,
        server_id: &str,
        credential: &SecretString,
    ) -> Result<(), SinkError> {
        // The exchange logs SinkError. Database messages may contain the credential row.
        let failed = || SinkError::Store {
            message: "BYOK credential write failed".to_owned(),
        };
        let rows = McpTableStore::new(Some(self.stores.client()), Arc::clone(&self.publish))
            .map_err(|_error| failed())?;
        store_user_credential(
            &rows,
            &self.cipher,
            user_id,
            server_id,
            credential.expose_secret(),
        )
        .await
        .map_err(|_error| failed())
    }

    async fn invalidate_cache(&self, user_id: &str, server_id: &str) -> Result<(), SinkError> {
        // A mount can be built outside Tokio. Register the drain on the first write, inside the server runtime.
        self.drain.call_once(|| self.register_drain());
        // Register before checking admission so the drain includes any publish cancelled at its first yield.
        let _producer = self.producers.token();
        if self.producers.is_closed() {
            self.cache.invalidate_byok_credential(user_id, server_id);
        } else {
            invalidate_byok(&self.cache, self.peers.as_ref(), user_id, server_id).await;
        }
        Ok(())
    }
}
