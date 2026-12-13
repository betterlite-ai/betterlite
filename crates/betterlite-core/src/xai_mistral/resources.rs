use betterlite_http::proxy::outbound::RequestBody;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_openai::api::batch_records::WireDecodeLimits;
use betterlite_openai::xai_batches::execution::{CallContext, XaiBatches};
use betterlite_openai::xai_realtime::normalizer::{XaiRealtimeNormalizer, should_drop};
use http::Method;

use super::{Config, Dispatch, Json, NativeError, Read, resource, send};

pub fn xai_batches<'dispatch>(
    dispatch: &'dispatch Dispatch,
    id: &str,
    config: &Config,
    transport: ProxiedClient,
    limits: WireDecodeLimits,
) -> Result<(XaiBatches<ProxiedClient>, CallContext<'dispatch>), NativeError> {
    let target = dispatch.deployment(id)?;
    if !target.litellm_model.starts_with("xai/") {
        return Err(NativeError::Unsupported);
    }
    let context = CallContext {
        api_key: target.api_key.as_ref(),
        api_base: Some(target.api_base.as_str()).filter(|url| !url.is_empty()),
        timeout: target.timeout,
    };
    let settings = config.sections.xai_identity.clone();
    let service = XaiBatches {
        transport,
        settings,
        limits,
    };
    Ok((service, context))
}

pub async fn xai_event(
    dispatch: &Dispatch,
    id: &str,
    session: &mut XaiRealtimeNormalizer,
    event: Json,
) -> Result<Option<Json>, NativeError> {
    let replaced = std::mem::take(session);
    let answered = super::dispatch::invoke(
        dispatch,
        id,
        super::dispatch::Action::RealtimeEvent {
            normalizer: replaced,
            event,
        },
    )
    .await
    .map_err(NativeError::Dispatch)?;
    match answered {
        super::dispatch::Result::RealtimeEvent { normalizer, event } => {
            *session = normalizer;
            Ok(event)
        }
        super::dispatch::Result::Files(_)
        | super::dispatch::Result::Ocr(_)
        | super::dispatch::Result::RealtimeSession(_) => Err(NativeError::Unsupported),
    }
}

pub(crate) fn xai_event_direct(
    dispatch: &Dispatch,
    id: &str,
    session: &mut XaiRealtimeNormalizer,
    event: Json,
) -> Result<Option<Json>, NativeError> {
    if !dispatch.deployment(id)?.litellm_model.starts_with("xai/") {
        return Err(NativeError::Unsupported);
    }
    if should_drop(&event) {
        return Ok(None);
    }
    session.normalize(event).map(Some).map_err(|error| {
        tracing::debug!(%error, "closing the websocket at the content-part cache bound");
        NativeError::Close(1009)
    })
}

pub async fn read_resource(
    dispatch: &Dispatch,
    id: &str,
    read: Read<'_>,
    config: &Config,
    client: &ProxiedClient,
) -> Result<UpstreamResponse, NativeError> {
    let target = dispatch.deployment(id)?;
    let address = resource(target, read, config)?.ok_or(NativeError::Unsupported)?;
    send(target, client, address, Method::GET, RequestBody::Empty).await
}
