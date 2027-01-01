use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_anthropic::stream_state::state::IdSource;
use betterlite_config::loader::ConfigLoader;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_logging::callback_logger::resolver::LoggerResolver as _;
use betterlite_logging::otel::content_projections::{
    OutputResponse, StreamOutputAssembler, response_output,
};
use betterlite_logging::otel::logger_runtime::types::CallbackHooks;
use betterlite_logging::otel::model::utils::coercion::OtelModelValue;
use betterlite_logging::registry::error::RegistryError;
use opentelemetry::trace::{Span as _, Tracer as _, TracerProvider as _};
use serde::Deserialize;
use tokio::task::JoinSet;
use uuid::Uuid;

use super::support::boot;
use crate::app::callbacks::telemetry::LangfuseStreamAssembler;
use crate::routes::tests::state_in;
use crate::server::steps::stop_logging;

const OTEL: &str = "litellm_settings:\n  callbacks: [otel]\n";
const CHAT: &str = r#"[{"id":"demo","model":"gpt-4o","object":"chat.completion.chunk","created":1700000000,"choices":[{"index":0,"delta":{"role":"assistant","content":"or"}}]},{"choices":[{"index":0,"delta":{"content":"chid"},"finish_reason":"stop"}]}]"#;
const FRAMES: &str = r#"data: {"type":"message_start","message":{"id":"msg-1","type":"message","role":"assistant","model":"claude","usage":{"input_tokens":10,"output_tokens":1}}}

data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}

data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"iris"}}

data: {"type":"content_block_stop","index":0}

data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}

data: {"type":"message_stop"}

"#;

struct FixedIds;

#[derive(Deserialize)]
struct Observation {
    id: String,
    created: i64,
}

impl IdSource for FixedIds {
    fn next_id(&self) -> Uuid {
        Uuid::nil()
    }
}

#[test]
fn stream_observations_use_injected_defaults_and_keep_provider_fields() {
    let assembler = LangfuseStreamAssembler {
        now: || 1_800_000_000,
        ids: FixedIds,
    };
    let sse = assembler
        .assemble_sse(&[FRAMES.as_bytes().to_vec()])
        .unwrap();
    let generated: Observation = transcode(&sse).unwrap();
    assert_eq!(generated.id, format!("chatcmpl-{}", Uuid::nil()));
    assert_eq!(generated.created, 1_800_000_000);

    let chunks: Vec<OtelModelValue> = serde_json::from_str(CHAT).unwrap();
    let chat = assembler.assemble_chat(&chunks, None).unwrap();
    let observed: Observation = transcode(&chat).unwrap();
    assert_eq!(observed.id, "demo");
    assert_eq!(observed.created, 1_700_000_000);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resolving_a_callback_does_not_select_the_provider() {
    let lookup = BTreeMap::from([
        ("LITELLM_OTEL_V2".to_owned(), "true".to_owned()),
        ("OTEL_EXPORTER".to_owned(), "in_memory".to_owned()),
    ]);
    let config = ConfigLoader {
        lookup: lookup.clone(),
    }
    .load(OTEL)
    .unwrap();
    let state = state_in(&config, lookup);
    let slot = &state.callback_loggers;
    let runtime = slot.runtime.as_ref().unwrap().as_ref().unwrap();
    let callback = slot.resolve("otel", &BTreeMap::new()).unwrap().unwrap();
    assert!(runtime.published.lock().unwrap().is_none());
    slot.select_provider();
    assert!(runtime.published.lock().unwrap().is_some());
    assert!(runtime.fan_out.lock().unwrap().fan_out.is_some());
    assert!(Arc::ptr_eq(&slot.existing("otel").unwrap(), &callback));
    state.shared.shutdown.start_shutdown();
    stop_logging(&state).await.unwrap();
    assert!(runtime.published.lock().unwrap().is_none());
    assert!(runtime.fan_out.lock().unwrap().fan_out.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn configured_otel_runtime() {
    let lookup = BTreeMap::from([
        ("LITELLM_OTEL_V2".to_owned(), "true".to_owned()),
        ("OTEL_EXPORTER".to_owned(), "in_memory".to_owned()),
    ]);
    let booted = boot("", lookup, OTEL).await;
    assert!(booted.state.auth_admission.destinations.is_some());
    let slot = &booted.state.callback_loggers;
    let runtime = slot.runtime.as_ref().unwrap().as_ref().unwrap();
    let callback = slot.existing("otel").unwrap();
    let again = slot.resolve("otel", &BTreeMap::new()).unwrap().unwrap();
    assert!(Arc::ptr_eq(&callback, &again));
    {
        let loggers = runtime.loggers.lock().unwrap();
        let [only] = loggers.as_slice() else {
            panic!("one configured callback must build one logger")
        };
        assert!(Arc::ptr_eq(&only.callback, &callback));
        assert!(matches!(
            only.hooks.as_ref(),
            Some(CallbackHooks::Generic(_))
        ));
    }
    let provider = runtime.published.lock().unwrap().clone().unwrap();
    let tracer = provider.tracer("test");
    assert!(tracer.start("before shutdown").is_recording());
    stream_outputs(runtime.assembler.as_ref());
    booted.stop(&mut JoinSet::new()).await;
    assert!(!tracer.start("after shutdown").is_recording());
}

fn stream_outputs(assembler: &dyn StreamOutputAssembler) {
    let chunks: Vec<OtelModelValue> = serde_json::from_str(CHAT).unwrap();
    let messages =
        serde_json::from_str::<Vec<OtelModelValue>>(r#"[{"role":"user","content":"flower"}]"#)
            .unwrap();
    let answer = assembler.assemble_chat(&chunks, Some(&messages)).unwrap();
    let chat = response_output(&OutputResponse::ModelResponse(&answer)).unwrap();
    assert!(chat.contains(r#""content":"orchid""#), "{chat}");
    assert!(assembler.assemble_chat(&[], None).is_none());
    let frames = FRAMES
        .as_bytes()
        .chunks(31)
        .map(<[u8]>::to_vec)
        .collect::<Vec<_>>();
    let raw = assembler.assemble_sse(&frames).unwrap();
    let sse = response_output(&OutputResponse::ModelResponse(&raw)).unwrap();
    assert!(sse.contains(r#""content":"iris""#), "{sse}");
    assert!(
        assembler
            .assemble_sse(&[b"data: {}\n\n".to_vec()])
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabled_v2_keeps_legacy() {
    let lookup = BTreeMap::from([("OTEL_EXPORTER".to_owned(), "in_memory".to_owned())]);
    let booted = boot("", lookup, OTEL).await;
    let slot = &booted.state.callback_loggers;
    assert!(booted.state.auth_admission.destinations.is_none());
    assert!(slot.runtime.as_ref().unwrap().is_none());
    assert!(slot.existing("otel").is_some());
    assert!(slot.management.is_some());
    booted.stop(&mut JoinSet::new()).await;
}

#[tokio::test]
async fn invalid_v2_rejects_resolution() {
    let lookup = BTreeMap::from([
        ("LITELLM_OTEL_V2".to_owned(), "true".to_owned()),
        (
            "OTEL_SPAN_ATTRIBUTE_COUNT_LIMIT".to_owned(),
            "bad".to_owned(),
        ),
    ]);
    let config = ConfigLoader {
        lookup: lookup.clone(),
    }
    .load(OTEL)
    .unwrap();
    let state = state_in(&config, lookup);
    let slot = &state.callback_loggers;
    let Err(error) = &slot.runtime else {
        panic!("expected invalid attribute limit")
    };
    assert!(
        error
            .to_string()
            .contains("OTEL_SPAN_ATTRIBUTE_COUNT_LIMIT")
    );
    let result = slot.resolve("otel", &BTreeMap::new());
    assert!(matches!(result, Err(RegistryError::UnavailableAdapter { name }) if name == "otel"));
    assert!(slot.existing("otel").is_none());
}
