use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::content_filter_actions::ContentFilterSource;
use betterlite_guardrails::content_filter_inputs::error::ArgumentFilterError;
use betterlite_guardrails::content_filter_streaming::error::StreamFilterError;
use betterlite_guardrails::content_filter_streaming::hook::{StreamFilterCall, stream_filter_hook};
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_message_scope::StreamItem;
use futures_util::future::join;
use tokio::sync::mpsc::{self, Receiver, Sender};

use super::content_filter::ContentFilterHook;
use crate::guardrail_dispatch::stream::VendorStream;

// the filter yields one chunk for every chunk it reads, so one slot each way keeps bytes in order
const FILTER_QUEUE: usize = 1;

pub(super) async fn filter_stream<'call>(
    hook: &ContentFilterHook,
    stream: VendorStream<'call>,
) -> Result<Option<VendorStream<'call>>, GuardrailFailure> {
    let VendorStream {
        key: _caller,
        data,
        input,
        output,
    } = stream;
    let source = ContentFilterSource {
        categories: &hook.guard.loaded_categories,
        patterns: &hook.guard.compiled_patterns,
        blocked_words: &hook.words,
        pattern_redaction_format: &hook.guard.pattern_redaction_format,
        keyword_redaction_tag: &hook.guard.keyword_redaction_tag,
    };
    let (feed, chunks) = mpsc::channel(FILTER_QUEUE);
    let (filtered_sender, filtered) = mpsc::channel(FILTER_QUEUE);
    // LiteLLM's hook accepts the caller's key and never reads it
    let mut call = StreamFilterCall {
        user_api_key_dict: None,
        request_data: data,
        log_target: None,
    };
    let filter = stream_filter_hook(chunks, filtered_sender, &hook.settings, &source, &mut call);
    let (outcome, ()) = join(filter, relay(input, feed, filtered, output)).await;
    match outcome {
        Ok(()) => Ok(None),
        // the argument error's Blocked arm is the public way to LiteLLM's 400 detail for a block
        Err(StreamFilterError::Blocked { detail }) => {
            Err(ArgumentFilterError::Blocked { detail }.into_failure())
        }
        Err(error @ (StreamFilterError::Record(_) | StreamFilterError::Base(_))) => {
            Err(GuardrailFailure::Other(error.to_string()))
        }
    }
}

// LiteLLM yields a chunk that is not a ModelResponseStream as it came, so bytes skip the filter
async fn relay(
    mut input: Receiver<StreamItem>,
    feed: Sender<GuardrailValue>,
    mut filtered: Receiver<GuardrailValue>,
    output: Sender<StreamItem>,
) {
    while let Some(item) = input.recv().await {
        let passed = match item {
            StreamItem::Json(chunk) => {
                if feed.send(chunk).await.is_err() {
                    return;
                }
                let Some(scanned) = filtered.recv().await else {
                    return;
                };
                StreamItem::Json(scanned)
            }
            StreamItem::Bytes(bytes) => StreamItem::Bytes(bytes),
        };
        if output.send(passed).await.is_err() {
            return;
        }
    }
}
