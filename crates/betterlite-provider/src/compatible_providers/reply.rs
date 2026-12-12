use super::error::BindingError;
use crate::openai_dispatch::OpenAi;
use crate::operation::{ChatCompletion, OperationError, OperationResult, success};
use crate::prepared::{PreparedKind, PreparedRequest, Upstream};
use crate::provider::Adapter as _;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::compatible_wire::system_clock;
use betterlite_openai::host_model_identity::{
    HostReplyMode, ReplyDefaults, decode_host_named_reply,
};
use betterlite_prompts::arguments::json::{Json, Object};
use uuid::Uuid;

pub(super) fn decode(
    provider: ProviderId,
    prepared: &PreparedRequest,
    upstream: Upstream,
) -> Result<OperationResult, OperationError> {
    if provider == ProviderId::Bytez
        && let PreparedKind::Chat(chat) = prepared.kind()
    {
        return super::bytez_reply::decode(chat, upstream).map_err(OperationError::from);
    }
    if matches!(provider, ProviderId::Clarifai | ProviderId::Compactifai)
        && matches!(prepared.kind(), PreparedKind::Chat(_))
    {
        return named_reply(provider, prepared, upstream).map_err(OperationError::from);
    }
    OpenAi.decode(prepared, upstream)
}

fn named_reply(
    provider: ProviderId,
    prepared: &PreparedRequest,
    upstream: Upstream,
) -> Result<OperationResult, BindingError> {
    let (PreparedKind::Chat(chat), Upstream::Buffered(response)) = (prepared.kind(), upstream)
    else {
        return Err(BindingError::Operation(
            OperationError::UnsupportedOperation {
                provider: provider.to_string(),
                operation: String::from("named reply"),
            },
        ));
    };
    let body: Object = serde_json::from_slice(&chat.http.body)?;
    let model = body.get("model").and_then(Json::as_str).unwrap_or_default();
    let mode = if provider == ProviderId::Clarifai {
        HostReplyMode::Clarifai {
            request_model: model,
        }
    } else {
        HostReplyMode::Compactifai {
            request_model: model,
            json_mode: body.get("json_mode") == Some(&Json::Bool(true)),
        }
    };
    let buffered = success(response)?;
    let reply = decode_host_named_reply(
        &buffered.body,
        mode,
        ReplyDefaults {
            identifier: Uuid::new_v4,
            clock: system_clock,
        },
    )?;
    Ok(OperationResult::Chat(ChatCompletion::OpenAi(Box::new(
        reply.for_client(chat.client_model.as_deref()),
    ))))
}
