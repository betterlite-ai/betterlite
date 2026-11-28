use betterlite_bedrock::image_call::transport::ClientFactory;
use betterlite_core::api::vector_store_http_write::service::{
    ClientKind, ClientSource, WriteTransport,
};

use self::error::ImageEditHttpError;
use self::service::{ImageEditCall, ImageEditDeps, ImageEditOutcome, LogContext, prepare};
use crate::api::image_contracts::edit::BaseImageEditConfig;
use crate::bedrock_image_dispatch::call::Transport;

pub mod asynchronous;
pub mod error;
mod facts;
mod request;
pub mod service;
mod tests;

// LiteLLM's image_edit_handler: the sync transform over the prepared request, then the tail both handlers run
pub async fn image_edit_handler<C, S>(
    deps: &ImageEditDeps<'_, C, S>,
    call: &ImageEditCall<'_>,
    log: &mut LogContext<'_, '_>,
) -> Result<ImageEditOutcome, ImageEditHttpError<C::Error>>
where
    C: BaseImageEditConfig,
    S: ClientSource<Client: WriteTransport + Clone>,
{
    let prepared = prepare(ClientKind::Sync, deps, call)?;
    let transformed = deps.config.transform_image_edit_request(prepared.request());
    prepared.finish(transformed, log).await
}

// Copy so a leaf that hands the supplied client and factory on still consumes the transport it was given
impl<Factory> Clone for Transport<'_, Factory>
where
    Factory: ClientFactory,
{
    fn clone(&self) -> Self {
        *self
    }
}

impl<Factory> Copy for Transport<'_, Factory> where Factory: ClientFactory {}
