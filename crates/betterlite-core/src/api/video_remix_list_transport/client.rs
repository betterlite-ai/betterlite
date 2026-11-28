use std::error::Error as StdError;
use std::str::FromStr as _;

use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::identity::provider_id::ProviderId;

use super::error::VideoRemixListTransportError;
use super::fields;
use super::records::Params;
use crate::api::vector_store_http_write::service::{WriteRequest, WriteTransport};

// LiteLLM's sync HTTPHandler: a blocking post or get
pub trait VideoSyncClient: Send + Sync {
    fn send(&self, request: WriteRequest) -> Result<UpstreamResponse, TransportError>;
}

// The B173 pool: one sync client per TLS setting, one async client per provider name and TLS setting
pub trait VideoClientSource: Send + Sync {
    type SyncClient: VideoSyncClient;
    type AsyncClient: WriteTransport;
    type Error: StdError + Send + Sync + 'static;

    fn sync_client(&self, ssl_verify: Option<bool>) -> Result<Self::SyncClient, Self::Error>;

    fn async_client(
        &self,
        provider: ProviderId,
        ssl_verify: Option<bool>,
    ) -> Result<Self::AsyncClient, Self::Error>;
}

// The client a call carries: a handler uses it only when its mode matches the path it runs
pub enum VideoClient<'call, Source: VideoClientSource> {
    Sync(&'call Source::SyncClient),
    Asynchronous(&'call Source::AsyncClient),
}

pub(super) enum Chosen<'call, Client> {
    Supplied(&'call Client),
    Pooled(Client),
}

impl<Client> Chosen<'_, Client> {
    pub(super) const fn get(&self) -> &Client {
        match self {
            Self::Supplied(client) => client,
            Self::Pooled(client) => client,
        }
    }
}

// The async path's client: a supplied one of the async kind, or the pool's client for the provider name, which fails before the try block
pub(super) fn choose_async<'call, Source>(
    source: &Source,
    supplied: Option<&'call Source::AsyncClient>,
    provider: &str,
    params: &Params,
) -> Result<Chosen<'call, Source::AsyncClient>, VideoRemixListTransportError>
where
    Source: VideoClientSource,
{
    let Some(client) = supplied else {
        let parsed = ProviderId::from_str(provider).map_err(|_unknown| {
            VideoRemixListTransportError::UnknownProvider {
                provider: provider.to_owned(),
            }
        })?;
        let ssl_verify = fields::read::<bool>(params, "ssl_verify")?;
        let pooled = source.async_client(parsed, ssl_verify).map_err(|error| {
            VideoRemixListTransportError::Client {
                source: Box::new(error),
            }
        })?;
        return Ok(Chosen::Pooled(pooled));
    };
    Ok(Chosen::Supplied(client))
}
