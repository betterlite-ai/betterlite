use super::{Arc, ErrorClass, JsonValue, invalid, plain_error};
use async_trait::async_trait;
use betterlite_config::tls::{TlsPolicy, TlsPolicyError, Verification};
use betterlite_config::types::Config;
use betterlite_core::api::vector_store_http_write::service::WriteRequest;
use betterlite_core::api::video_character_transport::clients as character;
use betterlite_core::api::video_edit_transport::error::VideoClientError as EditError;
use betterlite_core::api::video_edit_transport::seams::VideoClientSource as EditSource;
use betterlite_core::api::video_remix_list_transport::client as remix;
use betterlite_core::api::video_status_transport::clients as status;
use betterlite_core::api::video_status_transport::records::StatusRequest;
use betterlite_core::api::videos_http_transport::client::{
    ClientError, ClientRequest, ClientSource,
};
use betterlite_http::interactions::base::clients::HttpClients;
use betterlite_http::interactions::base::{ClientError as BuildError, Params};
use betterlite_http::proxy::pool::PoolError;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_models::identity::provider_id::ProviderId;
use character::{AsyncSender, CharacterClients, SyncSender};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};

pub(in crate::router_video) struct Clients {
    pub(in crate::router_video) http: ProxiedClient,
    characters: AsyncSender,
}

type Built<T> = Result<T, BuildError>;
type Cached = Result<Arc<Clients>, ErrorClass>;

pub struct Pool {
    default: Cached,
    overrides: BTreeMap<bool, Cached>,
    paths: BTreeMap<String, Cached>,
}

impl Pool {
    pub fn new(
        config: &Config,
        environment: &BTreeMap<String, String>,
        client: &ProxiedClient,
        python_bundles: Option<&[&str]>,
    ) -> Result<Self, TlsPolicyError> {
        let policy = TlsPolicy::resolve(config, environment, None)?;
        let failed = |error: BuildError| plain_error(&error.to_string());
        let build = |tls: TlsPolicy| -> Built<Arc<Clients>> {
            let http = if python_bundles.is_none() && tls == policy {
                client.clone()
            } else {
                ProxiedClient::outbound_with_tls(&client.policy, &tls)?
            };
            let mut source = HttpClients::new(tls, Arc::clone(&client.policy));
            let characters = source.select_async(&Params::new(), None)?;
            Ok(Arc::new(Clients { http, characters }))
        };
        let mut overrides = BTreeMap::new();
        for verify in [true, false] {
            let tls = TlsPolicy::resolve(config, environment, Some(verify))?;
            if tls != policy {
                overrides.insert(verify, build(tls).map_err(failed));
            }
        }
        let mut paths = BTreeMap::new();
        for &path in python_bundles.unwrap_or_default() {
            paths.entry(path.to_owned()).or_insert_with(|| {
                let mut tls = policy.clone();
                tls.verification = Verification::CaFile(path.to_owned());
                tls.ca_file = Some(path.to_owned());
                build(tls).map_err(failed)
            });
        }
        Ok(Self {
            paths,
            default: build(policy.clone()).map_err(failed),
            overrides,
        })
    }

    pub(in crate::router_video) fn select(&self, verify: Option<&JsonValue>) -> Transport {
        let clients = match verify {
            None | Some(JsonValue::Null) => Some(&self.default),
            Some(JsonValue::Bool(flag)) => Some(self.overrides.get(flag).unwrap_or(&self.default)),
            Some(JsonValue::String(path)) => self.paths.get(path),
            Some(_) => None,
        };
        Transport {
            clients: clients
                .cloned()
                .unwrap_or_else(|| Err(invalid("ssl_verify"))),
            requested: AtomicBool::new(false),
        }
    }
}

// Only surface a cached TLS failure when a client is actually requested. Mocks skip this step.
pub struct Transport {
    pub(in crate::router_video) clients: Cached,
    pub(super) requested: AtomicBool,
}

impl Transport {
    fn ready<E>(&self, unavailable: E) -> Result<&Clients, E> {
        self.requested.store(true, Ordering::Relaxed);
        self.clients.as_deref().map_err(|_cached| unavailable)
    }
}

impl CharacterClients for &Transport {
    type AsyncClient = AsyncSender;
    type SyncClient = SyncSender;
    fn select_async(&mut self, _: &Params, _: Option<&AsyncSender>) -> Built<AsyncSender> {
        let clients = self.ready(BuildError::FieldType {
            field: "ssl_verify",
            expected: "a valid CA bundle",
        })?;
        Ok(clients.characters.clone())
    }
    fn select_sync(&mut self, _: &Params, _: Option<&SyncSender>) -> Built<SyncSender> {
        Err(BuildError::FieldType {
            field: "client",
            expected: "an async client",
        })
    }
}

impl ClientSource for Transport {
    type Client = ProxiedClient;
    fn client(&self, _: ClientRequest<'_>) -> Result<Self::Client, ClientError> {
        Ok(self.ready(PoolError::Closed)?.http.clone())
    }
}

impl EditSource for Transport {
    type Client = ProxiedClient;
    fn sync_client(&self, _: Option<bool>) -> Result<Self::Client, EditError> {
        Ok(self.ready(PoolError::Closed)?.http.clone())
    }
    fn async_client(&self, _: &str, _: Option<bool>) -> Result<Self::Client, EditError> {
        Ok(self.ready(PoolError::Closed)?.http.clone())
    }
}

impl remix::VideoClientSource for &Transport {
    type AsyncClient = ProxiedClient;
    type SyncClient = NoBlocking;
    type Error = PoolError;
    fn sync_client(&self, _: Option<bool>) -> Result<NoBlocking, PoolError> {
        Ok(NoBlocking)
    }
    fn async_client(&self, _: ProviderId, _: Option<bool>) -> Result<ProxiedClient, PoolError> {
        Ok(self.ready(PoolError::Closed)?.http.clone())
    }
}

impl status::ClientFactories for Transport {
    type Asynchronous = StatusClient;
    type Synchronous = NoBlocking;
    fn sync_client(&self, _: Option<bool>) -> Result<NoBlocking, PoolError> {
        Ok(NoBlocking)
    }
    fn async_client(&self, _: ProviderId, _: Option<bool>) -> Result<StatusClient, PoolError> {
        Ok(StatusClient(self.ready(PoolError::Closed)?.http.clone()))
    }
}

pub struct StatusClient(ProxiedClient);
#[async_trait]
impl status::AsyncClient for StatusClient {
    async fn send(&self, request: &StatusRequest) -> Result<UpstreamResponse, TransportError> {
        status::send_pooled(&self.0, request).await
    }
}

// Both core transports require a synchronous associated type. No router entry starts a blocking request.
pub struct NoBlocking;
impl status::SyncClient for NoBlocking {
    fn send(&self, _request: &StatusRequest) -> Result<UpstreamResponse, TransportError> {
        Err(TransportError::Closed)
    }
}

impl remix::VideoSyncClient for NoBlocking {
    fn send(&self, _request: WriteRequest) -> Result<UpstreamResponse, TransportError> {
        Err(TransportError::Closed)
    }
}
