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
use betterlite_core::api::videos_http_transport::client as video;
use betterlite_http::interactions::base::clients::HttpClients;
use betterlite_http::interactions::base::{ClientError as BuildError, Params};
use betterlite_http::proxy::pool::PoolError;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_logging::langfuse_projections::steering::recognized_bool;
use betterlite_models::identity::provider_id::ProviderId;
use character::{AsyncSender, CharacterClients, SyncSender};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

pub(in crate::router_video) struct Clients {
    pub(in crate::router_video) http: ProxiedClient,
    characters: AsyncSender,
}
type Built<T> = Result<T, BuildError>;
type Cached = Result<Arc<Clients>, ErrorClass>;
impl Clients {
    fn connect(client: &ProxiedClient, tls: TlsPolicy, shared: bool) -> Built<Arc<Self>> {
        let http = if shared {
            client.clone()
        } else {
            ProxiedClient::outbound_with_tls(&client.policy, &tls)?
        };
        let mut source = HttpClients::new(tls, Arc::clone(&client.policy));
        let characters = source.select_async(&Params::new(), None)?;
        Ok(Arc::new(Self { http, characters }))
    }
}

pub struct Pool(HashMap<JsonValue, Cached>);
impl Pool {
    pub fn new(
        config: &Config,
        environment: &BTreeMap<String, String>,
        client: &ProxiedClient,
        python_bundles: Option<&[(&str, Option<&str>)]>,
    ) -> Result<Self, TlsPolicyError> {
        let mut vars = environment.clone();
        if python_bundles.is_some() {
            vars.retain(|key, path| key != "SSL_CERT_FILE" || Path::new(path).exists());
        }
        let policy = TlsPolicy::resolve(config, &vars, None)?;
        let verified = TlsPolicy::resolve(config, &vars, Some(true))?;
        let build = |tls: TlsPolicy| {
            let shared = python_bundles.is_none() && tls == policy;
            Clients::connect(client, tls, shared).map_err(|error| plain_error(&error.to_string()))
        };
        let enabled = build(verified.clone());
        let disabled = build(TlsPolicy::resolve(config, &vars, Some(false))?);
        let default = match &policy.verification {
            Verification::Disabled => disabled.clone(),
            Verification::CaFile(path) if policy != verified && Path::new(path).exists() => {
                build(policy.clone())
            }
            Verification::Enabled | Verification::CaFile(_) => enabled.clone(),
        };
        let mut cache = HashMap::new();
        let lookup = |key: &str| environment.get(key).map(String::as_str);
        for &(raw, reference) in python_bundles.unwrap_or_default() {
            let value = reference.map_or(Some(raw), |key| lookup(key).filter(|v| !v.is_empty()));
            let key = JsonValue::String(raw.to_owned());
            cache.entry(key).or_insert_with(|| match value {
                None => default.clone(),
                Some(path) if Path::new(path).exists() => {
                    let mut tls = verified.clone();
                    tls.ca_file = Some(path.to_owned());
                    tls.verification = Verification::CaFile(path.to_owned());
                    build(tls)
                }
                Some(text) if recognized_bool(text) == Some(false) => disabled.clone(),
                Some(_) => enabled.clone(),
            });
        }
        cache.insert(JsonValue::Null, default);
        cache.insert(JsonValue::Bool(true), enabled);
        cache.insert(JsonValue::Bool(false), disabled);
        Ok(Self(cache))
    }

    pub(in crate::router_video) fn select(&self, verify: Option<&JsonValue>) -> Transport {
        let key = verify.unwrap_or(&JsonValue::Null);
        let clients = self.0.get(key).cloned();
        Transport {
            clients: clients.unwrap_or_else(|| Err(invalid("ssl_verify"))),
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

impl video::ClientSource for Transport {
    type Client = ProxiedClient;
    fn client(&self, _: video::ClientRequest<'_>) -> Result<Self::Client, video::ClientError> {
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
