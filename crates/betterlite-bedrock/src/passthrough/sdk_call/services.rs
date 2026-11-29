use crate::passthrough::chat_config::PassthroughChatConfig;
use crate::passthrough::native_reply::PassthroughReplyTransform;
use crate::passthrough::stream_log::PassthroughStreamAssembler;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_streaming::collected_assembly::counter::CollectedCounter;
// The three B658 services one pass-through call logs a Bedrock reply and stream through
pub(super) struct LoggingServices {
    pub(super) selector: PassthroughChatConfig,
    pub(super) transform: PassthroughReplyTransform,
    pub(super) assembler: PassthroughStreamAssembler,
}
// The environment carries no logging state, so a missing counter or redactor leaves the call logging nothing.
pub(super) fn logging_services() -> Option<LoggingServices> {
    let Some(counter) = CollectedCounter::bundled() else {
        tracing::error!(
            "the Bedrock pass-through logging needs the bundled cl100k_base vocabulary, so replies and streams are not logged"
        );
        return None;
    };
    let redactor = match Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH) {
        Ok(redactor) => redactor,
        Err(error) => {
            tracing::error!(
                %error,
                "the Bedrock pass-through logging needs a default redactor, so replies and streams are not logged"
            );
            return None;
        }
    };
    Some(LoggingServices {
        selector: PassthroughChatConfig,
        transform: PassthroughReplyTransform {
            redactor,
            counter: counter.clone(),
        },
        assembler: PassthroughStreamAssembler { counter },
    })
}
