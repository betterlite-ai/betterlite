use std::collections::BTreeMap;

use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::api::responses_id_security::{
    ResponsesIdSecurity, error::ResponsesIdSecurityError,
};
use betterlite_models::decisions::Json;
use betterlite_openai::api::responses_event_records::records::{
    GenericEvent, ResponsesAPIStreamingResponse,
};
use betterlite_openai::response_events::event_decode::{
    DecodedStreamResponse, EventClass, KnownClass, ResponseEventDecodeError, decode_response_event,
};
use betterlite_openai::volcengine_responses::error::VolcengineResponsesError;
use betterlite_openai::volcengine_responses::stream::decode_stream_event;
use betterlite_openai::xai_responses::{restate_stream_event, restates_terminal_event};
use betterlite_secrets::secret_codec::{NonceSource, diagnostics::SecretDiagnostics};
use indexmap::IndexMap;

use crate::auth::auth_identity::AuthContext;

#[derive(Debug, thiserror::Error)]
pub(in crate::api::responses_routes) enum EventError {
    #[error(transparent)]
    Decode(#[from] ResponseEventDecodeError),
    #[error(transparent)]
    Rewrite(#[from] ResponseRewriteError),
    #[error(transparent)]
    Security(#[from] ResponsesIdSecurityError),
    #[error(transparent)]
    Raw(#[from] serde_json::Error),
    #[error(transparent)]
    Volcengine(#[from] VolcengineResponsesError),
}

pub(super) fn protect<N, D>(
    mut body: IndexMap<String, Json>,
    policy: &ResponsesIdSecurity<'_, N, D>,
    context: Option<&AuthContext>,
    rewritten: &mut BTreeMap<String, String>,
) -> Result<IndexMap<String, Json>, EventError>
where
    N: NonceSource,
    D: SecretDiagnostics,
{
    if let Some(auth) = context {
        let kind = match body.shift_remove("type") {
            Some(Json::Text(name)) => name,
            None
            | Some(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_),
            ) => String::new(),
        };
        let mut record = ResponsesAPIStreamingResponse::Generic(GenericEvent {
            r#type: kind,
            extra: body.into_iter().collect(),
        });
        policy.rewrite_stream_chunk(
            Some("/v1/responses"),
            &mut record,
            &auth.principal,
            rewritten,
        )?;
        body = transcode(&record)?;
    }
    Ok(body)
}

// Volcengine's config decodes its own events and fills the fields one omits, so its record is what LiteLLM sends
pub(super) fn provider_event(
    bytes: &[u8],
    provider: &str,
) -> Result<(IndexMap<String, Json>, bool), EventError> {
    let volcengine = provider == "volcengine";
    let decoded = if volcengine {
        decode_stream_event(bytes)?
    } else {
        decode_response_event(bytes)?
    };
    let error_event = decoded.class() == EventClass::Known(KnownClass::Error);
    // LiteLLM re-serializes a provider event without the fields it never set; only the error code is coalesced.
    let mut body = match decoded {
        DecodedStreamResponse::Known { record, .. } if error_event || volcengine => {
            transcode(&record)?
        }
        DecodedStreamResponse::Known { .. } => {
            serde_json::from_slice::<IndexMap<String, Json>>(bytes)?
        }
        DecodedStreamResponse::Generic(record) => transcode(&record)?,
        DecodedStreamResponse::Lax { fields, .. } => fields,
    };
    let terminal = restates_terminal_event(body.get("type"));
    restate_stream_event(provider, terminal, &mut body)?;
    Ok((body, terminal))
}
