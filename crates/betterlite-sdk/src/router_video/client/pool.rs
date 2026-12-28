use super::{JsonValue, invalid};
use crate::call_wrapper::error::plain_error;
use async_trait::async_trait;
use betterlite_config::tls::{TlsPolicy, TlsPolicyError};
use betterlite_config::types::Config;
use betterlite_core::api::vector_store_http_write::service::WriteRequest;
use betterlite_core::api::video_character_transport::clients::{
    AsyncSender, CharacterClients, SyncSender,
};
use betterlite_core::api::video_edit_transport::error::VideoClientError as EditError;
use betterlite_core::api::video_edit_transport::seams::VideoClientSource as EditSource;
use betterlite_core::api::video_remix_list_transport::client::{
    VideoClientSource, VideoSyncClient,
};
use betterlite_core::api::video_status_transport::clients::{
    AsyncClient, ClientFactories, SyncClient, send_pooled,
};
use betterlite_core::api::video_status_transport::records::StatusRequest;
use betterlite_core::api::videos_http_transport::client::{
    ClientError, ClientRequest, ClientSource,
};
use betterlite_error::error::ErrorClass;
use betterlite_http::interactions::base::clients::HttpClients;
use betterlite_http::interactions::base::{ClientError as BuildError, Params};
use betterlite_http::proxy::pool::PoolError;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_models::identity::provider_id::ProviderId;
use std::collections::BTreeMap;
use std::sync::Arc;

pub struct Transport {
    pub(in crate::router_video) http: ProxiedClient,
    characters: AsyncSender,
}

type Built<T> = Result<T, BuildError>;

pub struct Pool {
    default: Built<Transport>,
    overrides: BTreeMap<bool, Built<Transport>>,
}

impl Pool {
    pub fn new(
        config: &Config,
        environment: &BTreeMap<String, String>,
        client: &ProxiedClient,
        shared: bool,
    ) -> Result<Self, TlsPolicyError> {
        let policy = TlsPolicy::resolve(config, environment, None)?;
        let build = |tls: TlsPolicy| -> Built<Transport> {
            let http = if shared && tls == policy {
                client.clone()
            } else {
                ProxiedClient::outbound_with_tls(&client.policy, &tls)?
            };
            let mut source = HttpClients::new(tls, Arc::clone(&client.policy));
            let characters = source.select_async(&Params::new(), None)?;
            Ok(Transport { http, characters })
        };
        let mut overrides = BTreeMap::new();
        for verify in [true, false] {
            let tls = TlsPolicy::resolve(config, environment, Some(verify))?;
            if tls != policy {
                overrides.insert(verify, build(tls));
            }
        }
        Ok(Self {
            default: build(policy.clone()),
            overrides,
        })
    }

    pub(in crate::router_video) fn select(
        &self,
        verify: Option<&JsonValue>,
    ) -> Result<&Transport, ErrorClass> {
        match verify {
            None | Some(JsonValue::Null) => &self.default,
            Some(JsonValue::Bool(flag)) => self.overrides.get(flag).unwrap_or(&self.default),
            Some(_) => return Err(invalid("ssl_verify")),
        }
        .as_ref()
        .map_err(|error| plain_error(&error.to_string()))
    }
}

impl CharacterClients for &Transport {
    type AsyncClient = AsyncSender;
    type SyncClient = SyncSender;

    fn select_async(&mut self, _: &Params, _: Option<&AsyncSender>) -> Built<AsyncSender> {
        Ok(self.characters.clone())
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
    fn client(&self, _request: ClientRequest<'_>) -> Result<Self::Client, ClientError> {
        Ok(self.http.clone())
    }
}

impl EditSource for Transport {
    type Client = ProxiedClient;
    fn sync_client(&self, _: Option<bool>) -> Result<Self::Client, EditError> {
        Ok(self.http.clone())
    }

    fn async_client(&self, _: &str, _: Option<bool>) -> Result<Self::Client, EditError> {
        Ok(self.http.clone())
    }
}

impl VideoClientSource for &Transport {
    type AsyncClient = ProxiedClient;
    type SyncClient = NoBlocking;
    type Error = PoolError;
    fn sync_client(&self, _: Option<bool>) -> Result<NoBlocking, PoolError> {
        Ok(NoBlocking)
    }
    fn async_client(&self, _: ProviderId, _: Option<bool>) -> Result<ProxiedClient, PoolError> {
        Ok(self.http.clone())
    }
}

impl ClientFactories for Transport {
    type Asynchronous = StatusClient;
    type Synchronous = NoBlocking;
    fn sync_client(&self, _: Option<bool>) -> Result<NoBlocking, PoolError> {
        Ok(NoBlocking)
    }
    fn async_client(&self, _: ProviderId, _: Option<bool>) -> Result<StatusClient, PoolError> {
        Ok(StatusClient(self.http.clone()))
    }
}

pub struct StatusClient(ProxiedClient);

#[async_trait]
impl AsyncClient for StatusClient {
    async fn send(&self, request: &StatusRequest) -> Result<UpstreamResponse, TransportError> {
        send_pooled(&self.0, request).await
    }
}

// Both core transports require a synchronous associated type. No router entry starts a blocking request.
pub struct NoBlocking;

impl SyncClient for NoBlocking {
    fn send(&self, _request: &StatusRequest) -> Result<UpstreamResponse, TransportError> {
        Err(TransportError::Closed)
    }
}

impl VideoSyncClient for NoBlocking {
    fn send(&self, _request: WriteRequest) -> Result<UpstreamResponse, TransportError> {
        Err(TransportError::Closed)
    }
}
