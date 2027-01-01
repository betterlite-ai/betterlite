#![cfg(test)]

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fs::read_to_string;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use betterlite_auth::reservation_settlement::adjust::AdjustmentMode;
use betterlite_auth::reservation_settlement::error::SettlementError;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::reservation_settlement::reconcile::ReservationFinality;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::spend_writes::error::{LayersError, SpendWriteError};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::assistant_keepalive::PingSetting;
use betterlite_config::types::Config;
use betterlite_tokenizer::count::runtime::runtime_counter;
use bytes::Bytes;
use futures_util::StreamExt as _;
use futures_util::stream;
use rstest::rstest;
use rust_decimal::Decimal;
use tempfile::NamedTempFile;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio::time::sleep;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;
use tracing::subscriber::set_default;

use super::cost::cost_injection;
use super::release::ProxyReservationRelease;
use super::{ProxyMessagesStreams, shared_stream_generator};
use crate::app::inference::chat_stream::logging::{ChatRequestLogging, disconnect_cleanup};
use crate::app::inference::router_completion::tests::install_router;
use crate::management_effects::wrapper::default_management_auth;
use crate::routes::tests::{router, state_for};
use crate::shared_stream::ports::ReservationRelease as _;
use crate::shared_stream::tail::ANTHROPIC_PING_CHUNK;
use crate::spend::settlement::ports::ReservationSettlement;
use crate::state::ServerState;
use crate::stream_cleanup::cleanup::DisconnectCleanup;

const MASTER_KEY: &str = "sk-ping-test";
const MESSAGE_START: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_ping\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-haiku-4-5-20251001\",\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":2,\"output_tokens\":0}}}\n\n";
const REST: &str = "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\nevent: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":1}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
const REQUEST_BODY: &str = "{\"model\":\"messages-test\",\"max_tokens\":16,\"messages\":[{\"role\":\"user\",\"content\":\"hello\"}],\"stream\":true}";

// the settlement port, recording every call it gets and failing a reconcile when told to
#[derive(Default)]
struct RecordingSettlement {
    calls: Mutex<Vec<String>>,
    fails: bool,
}

impl RecordingSettlement {
    fn recorded(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn record(&self, call: String) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call);
    }
}

#[async_trait]
impl ReservationSettlement for RecordingSettlement {
    async fn reconcile(
        &self,
        _reservation: &ReservationHandle,
        actual_cost: Decimal,
        finality: ReservationFinality,
        mode: AdjustmentMode,
    ) -> Result<(), SettlementError> {
        self.record(format!("reconcile {actual_cost} {finality:?} {mode:?}"));
        if self.fails {
            return Err(SettlementError::Write(SpendWriteError::from(
                LayersError::Unavailable,
            )));
        }
        Ok(())
    }

    async fn release(&self, _reservation: &ReservationHandle) -> Result<(), SettlementError> {
        self.record("release".to_owned());
        Ok(())
    }

    async fn invalidate(&self, _reservation: &ReservationHandle) -> Result<(), SettlementError> {
        self.record("invalidate".to_owned());
        Ok(())
    }
}

fn config(yaml: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
    .unwrap()
}

// B8633's cleanup over a request that keeps no logging object, as the route builds it
fn cleanup_for(state: &ServerState) -> Arc<DisconnectCleanup<UserAPIKeyAuth>> {
    let logging = Arc::new(ChatRequestLogging {
        logged: None,
        tracker: state.shared.http.tracker.clone(),
        now: SystemTime::now,
    });
    Arc::new(disconnect_cleanup(state, logging, ""))
}

fn open_reservation() -> ReservationHandle {
    ReservationHandle::new(Decimal::from(5), Vec::new(), Decimal::from(2))
}

// cancels one stream on a release over its own tracker and waits for the spawned settlement
async fn cancel(settlement: &Arc<RecordingSettlement>, reservation: Option<ReservationHandle>) {
    let tracker = TaskTracker::new();
    let port: Arc<dyn ReservationSettlement> = Arc::<RecordingSettlement>::clone(settlement);
    let release = ProxyReservationRelease {
        settlement: port,
        tracker: tracker.clone(),
        reservation,
    };
    release.release_on_cancel(&default_management_auth(None).unwrap());
    tracker.close();
    tracker.wait().await;
}

#[tokio::test]
async fn a_cancel_settles_the_reservation_once_at_its_input_cost() {
    let settlement = Arc::new(RecordingSettlement::default());
    cancel(&settlement, Some(open_reservation())).await;
    assert_eq!(settlement.recorded(), ["reconcile 2 Finalize Apply"]);
}

#[tokio::test]
async fn a_request_without_a_reservation_settles_nothing() {
    let settlement = Arc::new(RecordingSettlement::default());
    cancel(&settlement, None).await;
    assert!(settlement.recorded().is_empty());
}

#[tokio::test]
async fn a_failed_cancel_settlement_is_logged() {
    let log = NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(Arc::new(log.reopen().unwrap()))
        .finish();
    let guard = set_default(subscriber);
    let settlement = Arc::new(RecordingSettlement {
        calls: Mutex::new(Vec::new()),
        fails: true,
    });
    cancel(&settlement, Some(open_reservation())).await;
    drop(guard);
    assert_eq!(settlement.recorded(), ["reconcile 2 Finalize Apply"]);
    assert!(
        read_to_string(log.path())
            .unwrap()
            .contains("budget reservation release on cancel failed")
    );
}

#[rstest]
#[case::absent("", PingSetting::Seconds(15.0))]
#[case::number(
    "litellm_settings:\n  anthropic_sse_ping_interval_seconds: 1\n",
    PingSetting::Seconds(1.0)
)]
#[case::text(
    "litellm_settings:\n  anthropic_sse_ping_interval_seconds: \"abc\"\n",
    PingSetting::Text("abc".to_owned())
)]
#[tokio::test]
async fn the_generator_pings_at_the_configured_interval(
    #[case] yaml: &str,
    #[case] expected: PingSetting,
) {
    let state = state_for(&config(yaml));
    let ports = ProxyMessagesStreams {
        state: Arc::clone(&state),
        redactor: None,
        ptu_cost_attribution: false,
    };
    let generator = shared_stream_generator(&ports, cleanup_for(&state), None, None, None).await;
    assert_eq!(generator.anthropic_ping, Some(expected));
    let limits = generator.limits;
    assert_eq!(
        (
            limits.max_json_bytes,
            limits.max_event_bytes,
            limits.max_items
        ),
        (0x0100_0000, 0x0010_0000, 0x0001_0000)
    );
}

#[rstest]
#[case::off("", false)]
#[case::on("litellm_settings:\n  include_cost_in_streaming_usage: true\n", true)]
#[tokio::test]
async fn stream_cost_is_injected_only_with_the_flag(#[case] yaml: &str, #[case] injects: bool) {
    let state = state_for(&config(yaml));
    let client = Arc::new(state.shared.client.clone());
    let snapshot = state.shared.model_cost.load();
    let counter = Arc::new(runtime_counter(&state.config, &client, &snapshot.catalog).unwrap());
    let injection = cost_injection(&state, Some(&counter), false);
    assert_eq!(injection.is_some(), injects);
}

// message_start, then a pause longer than the ping interval before the other events
async fn quiet_stream() -> Response {
    let first = stream::once(async {
        Ok::<Bytes, Infallible>(Bytes::from_static(MESSAGE_START.as_bytes()))
    });
    let rest = stream::once(async {
        sleep(Duration::from_millis(1500)).await;
        Ok::<Bytes, Infallible>(Bytes::from_static(REST.as_bytes()))
    });
    Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(Body::from_stream(first.chain(rest)))
        .unwrap()
}

async fn quiet_upstream() -> (String, JoinSet<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        let _result = axum::serve(listener, Router::new().fallback(quiet_stream)).await;
    });
    (format!("http://{address}"), tasks)
}

#[tokio::test]
async fn messages_stream_gets_ping_event() {
    let (upstream, _server) = quiet_upstream().await;
    let yaml = format!(
        "general_settings:\n  master_key: {MASTER_KEY}\nlitellm_settings:\n  anthropic_sse_ping_interval_seconds: 1\nmodel_list:\n  - model_name: messages-test\n    litellm_params:\n      model: anthropic/claude-haiku-4-5-20251001\n      api_base: {upstream}\n      api_key: oracle-key\n"
    );
    let state = state_for(&config(&yaml));
    assert!(install_router(&state, false));
    let application = router(state, Router::new(), Router::new());
    let request = Request::post("/v1/messages")
        .header(header::CONTENT_TYPE, "application/json")
        .header("anthropic-version", "2023-06-01")
        .header("x-api-key", MASTER_KEY)
        .body(Body::from(REQUEST_BODY))
        .unwrap();
    let response = application.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body = String::from_utf8(bytes.to_vec()).unwrap();
    let start = body.find("event: message_start").unwrap();
    let ping = body.find(ANTHROPIC_PING_CHUNK).unwrap();
    let block = body.find("event: content_block_start").unwrap();
    assert!(start < ping && ping < block, "{body}");
}
