use betterlite_context::call_context::CallContext;
use betterlite_openai::realtime::connect::RealtimeConnectSettings;
use betterlite_openai::realtime::logging::RealtimeLogger;
use betterlite_openai::xai_realtime::connect::{XaiRealtimeConnection, prepare_connection};
use betterlite_openai::xai_realtime::session::patch_outgoing_session;

use crate::routes::CallType;

use super::super::dispatch::{self as native_dispatch, Action, Request};
use super::super::resources::require_xai;
use super::super::{Dispatch, Json, NativeError};
use super::OcrTranslations;

pub async fn ocr<T, Metadata, Client>(
    dispatch: &Dispatch,
    call_id: &str,
    id: &str,
    kind: CallType,
    context: &CallContext<'_, Metadata, Client>,
) -> Result<T, NativeError>
where
    T: OcrTranslations,
    Metadata: Sync,
    Client: Sync,
{
    let entry = Request {
        call_id: call_id.to_owned(),
        model_id: id.to_owned(),
        config: None,
        client: None,
        limits: None,
        normalizer: None,
        action: Action::Ocr(kind),
    };
    let registered = native_dispatch::execute(dispatch, entry, context).await?;
    let native_dispatch::Result::Ocr(selected) = registered else {
        return Err(NativeError::Unsupported);
    };
    T::HANDLERS
        .into_iter()
        .find(|(candidate, _)| *candidate == selected)
        .map(|(_, handler)| handler)
        .ok_or(NativeError::Unsupported)
}

pub(crate) fn ocr_direct<T>(dispatch: &Dispatch, id: &str, kind: CallType) -> Result<T, NativeError>
where
    T: OcrTranslations,
{
    if !dispatch
        .deployment(id)?
        .litellm_model
        .starts_with("mistral/")
    {
        return Err(NativeError::Unsupported);
    }
    T::HANDLERS
        .into_iter()
        .find(|(registered, _)| *registered == kind)
        .map(|(_, handler)| handler)
        .ok_or(NativeError::Unsupported)
}

pub fn xai_session(dispatch: &Dispatch, id: &str, session: Json) -> Result<Json, NativeError> {
    require_xai(dispatch, id)?;
    Ok(patch_outgoing_session(session))
}

pub fn xai_connection(
    dispatch: &Dispatch,
    id: &str,
    settings: &RealtimeConnectSettings<'_>,
    logger: &mut dyn RealtimeLogger,
) -> Result<XaiRealtimeConnection, NativeError> {
    let target = dispatch.deployment(id)?;
    let model = target
        .litellm_model
        .strip_prefix("xai/")
        .ok_or(NativeError::Unsupported)?;
    let base = Some(target.api_base.as_str()).filter(|value| !value.is_empty());
    let selected = RealtimeConnectSettings {
        model,
        api_base: base.or(settings.api_base),
        api_key: target.api_key.as_ref().or(settings.api_key),
        ..*settings
    };
    prepare_connection(&selected, logger).map_err(NativeError::from)
}
