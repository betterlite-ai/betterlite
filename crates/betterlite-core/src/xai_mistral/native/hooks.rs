use betterlite_openai::realtime::connect::RealtimeConnectSettings;
use betterlite_openai::realtime::logging::RealtimeLogger;
use betterlite_openai::xai_realtime::connect::{XaiRealtimeConnection, prepare_connection};
use betterlite_openai::xai_realtime::session::patch_outgoing_session;

use crate::routes::CallType;

use super::super::{Dispatch, Json, NativeError};
use super::OcrTranslations;

pub async fn ocr<T>(dispatch: &Dispatch, id: &str, kind: CallType) -> Result<T, NativeError>
where
    T: OcrTranslations,
{
    let registered =
        super::super::dispatch::invoke(dispatch, id, super::super::dispatch::Action::Ocr(kind))
            .await
            .map_err(NativeError::Dispatch)?;
    let super::super::dispatch::Result::Ocr(selected) = registered else {
        return Err(NativeError::Unsupported);
    };
    T::HANDLERS
        .into_iter()
        .find(|(registered, _)| *registered == selected)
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

pub async fn xai_session(
    dispatch: &Dispatch,
    id: &str,
    session: Json,
) -> Result<Json, NativeError> {
    let answered = super::super::dispatch::invoke(
        dispatch,
        id,
        super::super::dispatch::Action::RealtimeSession(session),
    )
    .await
    .map_err(NativeError::Dispatch)?;
    match answered {
        super::super::dispatch::Result::RealtimeSession(session) => Ok(session),
        super::super::dispatch::Result::Files(_)
        | super::super::dispatch::Result::Ocr(_)
        | super::super::dispatch::Result::RealtimeEvent { .. } => Err(NativeError::Unsupported),
    }
}

pub(crate) fn xai_session_direct(
    dispatch: &Dispatch,
    id: &str,
    session: Json,
) -> Result<Json, NativeError> {
    if !dispatch.deployment(id)?.litellm_model.starts_with("xai/") {
        return Err(NativeError::Unsupported);
    }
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
