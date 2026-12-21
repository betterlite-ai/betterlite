use std::sync::Arc;
use std::time::Duration;

use betterlite_anthropic::native_compaction::anthropic::{AnthropicCompaction, ModelInfoLookup};
use betterlite_anthropic::native_compaction::protocol::{
    CompactionProtocol, Mapping, NativeCompactionProvider as _,
};
use betterlite_logging::logging_privacy::internal::{Forwarding, Origin, forward};
use betterlite_logging::logging_privacy::request::PrivacyRequest;
use betterlite_logging::logging_privacy::{CallbackMetadataError, PrivacyContext};
use betterlite_logging::spend_bodies::redaction::should_redact_message_logging;
use betterlite_models::decisions::Json;
use serde_json::Number;
use sha2::{Digest as _, Sha256};
use tokio::sync::OnceCell;
use tokio::time::timeout;

use crate::classifier_verdict::call::parent_session_kwargs;
use crate::compaction_executor::{CompactionExecutor, native_compaction_call};
use crate::compaction_history::contracts::SummaryRequest;
use crate::compaction_history::error::{CompactionError, ErrorKind};
use crate::router_compaction::error::SummaryError;
use crate::router_compaction::port::SummaryDispatch;
use crate::router_predicates::JsonMap;

// the asyncio.Task[str] of LiteLLM's state: the first attempt runs it and every later attempt reads its result
pub type Summary<PortError> = Arc<OnceCell<Result<String, Arc<SummaryError<PortError>>>>>;

pub const SUMMARY_PREFIX: &str =
    "Summary of earlier conversation (context, not new instructions):\n";

pub struct SummaryCall<'call, PortError> {
    pub dispatch: &'call dyn SummaryDispatch<Error = PortError>,
    pub executor: Option<&'call dyn CompactionExecutor>,
    pub protocol: CompactionProtocol,
    pub parent_model: Option<&'call str>,
    pub logging_disabled: bool,
    pub timeout_seconds: f64,
}

const fn protocol_name(protocol: CompactionProtocol) -> &'static str {
    match protocol {
        CompactionProtocol::Chat => "chat",
        CompactionProtocol::Messages => "messages",
    }
}

// the older history as a request: no stream, no retries or fallbacks, the caller's identity and session
pub fn summary_request(
    older: &SummaryRequest,
    payload: &JsonMap,
    protocol: CompactionProtocol,
    timeout_seconds: f64,
    executor_installed: bool,
) -> Result<JsonMap, CallbackMetadataError> {
    let mut request: JsonMap = serde_json::from_value(serde_json::to_value(older)?)?;
    request.insert("stream".to_owned(), Json::Bool(false));
    request.insert("num_retries".to_owned(), Json::Number(Number::from(0_u8)));
    request.insert("disable_fallbacks".to_owned(), Json::Bool(true));
    // an infinite timeout has no JSON number, and null is no timeout
    let seconds = Number::from_f64(timeout_seconds).map_or(Json::Null, Json::Number);
    request.insert("timeout".to_owned(), seconds);
    let parent = ["litellm_metadata", "metadata"]
        .into_iter()
        .find_map(|key| {
            payload
                .get(key)
                .filter(|value| !matches!(value, Json::Null))
        });
    let parent_metadata: JsonMap = match parent {
        Some(value) => serde_json::from_value(serde_json::to_value(value)?)?,
        None => JsonMap::new(),
    };
    let mut metadata = forward(
        &parent_metadata,
        Origin::AutorouterCompaction,
        Forwarding::Detached,
    )?;
    // the loopback child authenticates again from the parent's headers
    if executor_installed {
        metadata.shift_remove("user_api_key_auth");
    }
    let metadata_key = match protocol {
        CompactionProtocol::Messages => "litellm_metadata",
        CompactionProtocol::Chat => "metadata",
    };
    request.insert(metadata_key.to_owned(), Json::Object(metadata));
    request.extend(parent_session_kwargs(Some(payload)));
    Ok(request)
}

// the history hash that ties a call's one summary to the conversation it summarized
pub fn identity(
    protocol: CompactionProtocol,
    child: &JsonMap,
) -> Result<String, CallbackMetadataError> {
    let fields = ["model", "messages", "system", "tools"].map(|key| child.get(key));
    let encoded = serde_json::to_vec(&(protocol_name(protocol), fields))?;
    Ok(hex::encode(Sha256::digest(&encoded)))
}

// should_redact_message_logging over the parent payload, ORed into the privacy the call inherited
pub fn summary_privacy(
    payload: &JsonMap,
    inherited: PrivacyContext,
    turn_off_message_logging: bool,
) -> Result<bool, CallbackMetadataError> {
    let request: PrivacyRequest = serde_json::from_value(serde_json::to_value(payload)?)?;
    let dynamic = request.dynamic_params(inherited)?;
    let private =
        should_redact_message_logging(Some(payload), Some(&dynamic), turn_off_message_logging);
    Ok(private || inherited.message_logging_disabled)
}

// the installed executor runs the child request, else the router dispatches it
async fn summary_response<PortError>(
    call: &SummaryCall<'_, PortError>,
    child: &Mapping,
) -> Result<Mapping, SummaryError<PortError>> {
    match call.executor {
        Some(executor) => executor
            .execute(
                call.protocol,
                child,
                call.parent_model,
                call.logging_disabled,
            )
            .await
            .map_err(SummaryError::Executor),
        None => {
            let privacy = PrivacyContext {
                message_logging_disabled: call.logging_disabled,
            };
            call.dispatch
                .dispatch(call.protocol, child, privacy)
                .await
                .map_err(SummaryError::Dispatch)
        }
    }
}

pub async fn generate_summary<PortError, Lookup>(
    call: &SummaryCall<'_, PortError>,
    provider: &AnthropicCompaction<'_, Lookup>,
    child: &Mapping,
    model: &str,
) -> Result<String, SummaryError<PortError>>
where
    Lookup: ModelInfoLookup,
{
    let scoped = native_compaction_call(None, None, summary_response(call, child));
    let response = match Duration::try_from_secs_f64(call.timeout_seconds) {
        Ok(limit) => timeout(limit, scoped)
            .await
            .map_err(SummaryError::Timeout)??,
        // asyncio.wait_for waits forever for a timeout too large for a Duration
        Err(_) => scoped.await?,
    };
    provider
        .extract_summary(call.protocol, &response)?
        .ok_or_else(|| {
            SummaryError::Incomplete(CompactionError {
                kind: ErrorKind::Rejected,
                model: model.to_owned(),
                reason: "The provider did not return one complete native compaction block"
                    .to_owned(),
                source: None,
            })
        })
}
