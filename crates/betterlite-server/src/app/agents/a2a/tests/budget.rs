use std::io;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_stream::stream;
use axum::body::{Body, Bytes};
use axum::http::{Request, StatusCode};
use axum::middleware::from_fn_with_state;
use axum::routing::post;
use axum::{Extension, Router};
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_proxy::agent_endpoints::a2a_stream::MEDIA_TYPE;
use betterlite_proxy::agent_endpoints::a2a_stream::keepalive::PING;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use betterlite_server_mcp::agent_endpoints::a2a_routes::INVOKE_PATH;
use betterlite_server_mcp::agent_endpoints::a2a_routes::stream_hooks::StreamKey;
use futures_util::StreamExt as _;
use rstest::rstest;
use rust_decimal::Decimal;
use tokio::time::sleep;
use tower::ServiceExt as _;

use super::{
    MASTER_KEY, Settlements, StreamBudget, drain_tasks, key, keyed_state, route_state, routes,
    with_key_auth,
};
use crate::app::agents::a2a::reservation::hold_for_stream;
use crate::state::ServerState;

fn budget_route(
    state: &Arc<ServerState>,
    settlements: &Arc<Settlements>,
    media: &'static str,
    event: Option<Result<&'static str, &'static str>>,
) -> Router {
    let budget = StreamBudget {
        logging: Arc::clone(&state.shared.proxy_logging),
        settlement: Arc::<Settlements>::clone(settlements),
        releaser: Arc::<Settlements>::clone(settlements),
        tracker: state.shared.http.tracker.clone(),
    };
    let handler = post(
        move |Extension(stream): Extension<StreamKey<UserAPIKeyAuth>>| async move {
            if media == MEDIA_TYPE {
                stream.0.set(key()).unwrap();
            }
            let body = Body::from_stream(stream! {
                sleep(Duration::from_secs(31)).await;
                if let Some(frame) = event {
                    yield frame.map(|text| Bytes::from_static(text.as_bytes())).map_err(io::Error::other);
                }
            });
            ([("content-type", media)], body)
        },
    );
    let built = route_state(state).unwrap();
    let hooks = Arc::clone(&built.generator.hooks);
    let application = Router::new()
        .route(INVOKE_PATH, handler)
        .route_layer(from_fn_with_state(
            (Arc::new(budget), hooks),
            hold_for_stream,
        ));
    with_key_auth(application, state)
}

#[rstest]
#[case::keepalive(Some(Ok(PING)), 1, 0)]
#[case::delivered(Some(Ok("data: {}\n\n")), 0, 1)]
#[case::hook_rejected(Some(Err("rejected by the first hook")), 0, 1)]
#[case::complete(None, 0, 1)]
#[tokio::test(start_paused = true)]
async fn only_an_undelivered_stream_cancels_after_the_header_deadline(
    #[case] event: Option<Result<&'static str, &'static str>>,
    #[case] cancellations: usize,
    #[case] releases: usize,
) {
    let state = keyed_state();
    let settlements = Arc::new(Settlements::default());
    let app = budget_route(&state, &settlements, MEDIA_TYPE, event);
    let slot = ReservationSlot::default();
    slot.set(ReservationHandle::new(
        Decimal::ONE,
        Vec::new(),
        Decimal::ZERO,
    ));
    let request = Request::post("/a2a/helper")
        .extension(slot.clone())
        .header("authorization", format!("Bearer {MASTER_KEY}"))
        .body(Body::from("{}"))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(slot.0.lock().unwrap().is_none());
    let mut frames = response.into_body().into_data_stream();
    let first = frames.next().await;
    match event {
        Some(Ok(text)) => assert_eq!(first.unwrap().unwrap(), text.as_bytes()),
        Some(Err(text)) => assert_eq!(first.unwrap().unwrap_err().to_string(), text),
        None => assert!(first.is_none()),
    }
    drop(frames);
    drain_tasks(&state).await;
    assert_eq!(settlements.reconciled.lock().unwrap().len(), cancellations);
    assert_eq!(settlements.released.load(Ordering::SeqCst), releases);
}

#[tokio::test]
async fn nonstream_reservations_stay_with_the_edge() {
    let state = keyed_state();
    let settlements = Arc::new(Settlements::default());
    let app = budget_route(&state, &settlements, "application/json", None);
    let slot = ReservationSlot::default();
    slot.set(ReservationHandle::new(
        Decimal::ONE,
        Vec::new(),
        Decimal::ZERO,
    ));
    let request = Request::post("/a2a/helper")
        .extension(slot.clone())
        .header("authorization", format!("Bearer {MASTER_KEY}"))
        .body(Body::from("{}"))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    drop(response);
    assert!(slot.0.lock().unwrap().is_some());
    drain_tasks(&state).await;
    assert!(settlements.reconciled.lock().unwrap().is_empty());
    assert_eq!(settlements.released.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn an_encoded_separator_cannot_extend_an_agent_id() {
    let state = keyed_state();
    let app = with_key_auth(routes(&state), &state);
    let request = Request::post("/a2a/hidden%2Fname")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}
