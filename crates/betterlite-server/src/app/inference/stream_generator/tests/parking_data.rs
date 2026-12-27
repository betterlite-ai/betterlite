use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, PoisonError};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;

use super::super::stream_generator;
use super::support::{RecordedCleanup, armed_parking, drained, frames, request, server_state};
use crate::guardrails::callback_caps::traits::ProxyCallback;
use crate::proxy_logging::deferred_stream::tests::support::{DataWriter, WRITTEN};
use crate::proxy_logging::state::CallbackEntry;
use crate::stream_chunks::StreamItem;

#[tokio::test]
async fn parking_data_iterator_override_write_reaches_the_parkings_request_data() {
    let state = server_state("model_list: []\n");
    let writer: Arc<dyn ProxyCallback> = Arc::new(DataWriter);
    state
        .shared
        .proxy_logging
        .callbacks
        .write()
        .unwrap()
        .push(CallbackEntry::Built(writer));
    let runs = Arc::new(AtomicUsize::new(0));
    let parking = armed_parking(&runs);
    let cleanup = Arc::new(RecordedCleanup::default());
    let generator = stream_generator(&state, cleanup, Some(Arc::clone(&parking))).await;
    let items = vec![Ok(StreamItem::Text("plain".to_owned()))];
    let _written = frames(&generator, items, request(r#"{"model":"gpt-4o"}"#), false).await;
    drained(&parking).await;
    let data = parking
        .request_data
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(data.get(WRITTEN), Some(&GuardrailValue::Boolean(true)));
    assert_eq!(
        data.get("model"),
        Some(&GuardrailValue::Text("gpt-4o".to_owned()))
    );
    // the wrapper fired the parked log once the stage had written
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}
