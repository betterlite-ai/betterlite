use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::response::Response;
use axum::routing::get;
use betterlite_auth::reservation_settlement::error::SettlementError;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use betterlite_server_base::middleware::budget_release::{BudgetReleaseLayer, ReservationReleaser};
use betterlite_server_passthrough::passthrough_openai_routes::socket::{
    RouteSocket, SocketAuth, SocketFuture, SocketRoute, SocketServePort as _,
};
use rust_decimal::Decimal;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_util::task::TaskTracker;

use super::server_state;
use crate::app::pass_through::routes::sockets::AxumSocketServe;
use crate::app::pass_through::sockets::tests::support::RawClient;
use crate::state::ServerState;

#[derive(Default)]
struct LayerReleases(AtomicUsize);

#[async_trait]
impl ReservationReleaser for LayerReleases {
    type Reservation = ReservationHandle;
    type Error = SettlementError;

    async fn release(&self, _reservation: &ReservationHandle) -> Result<(), SettlementError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

fn greeting() -> SocketRoute {
    Box::new(
        |socket: Arc<dyn RouteSocket>, _key: Option<_>| -> SocketFuture {
            Box::pin(async move {
                socket.accept().await.unwrap();
                socket.send_text("held").await.unwrap();
                Response::new(Body::empty())
            })
        },
    )
}

// key auth stamped a reservation before the upgrade, as the proxy's key layer does
async fn reserved_socket(State(server): State<Arc<ServerState>>, mut request: Request) -> Response {
    let slot = request
        .extensions()
        .get::<ReservationSlot<ReservationHandle>>();
    let handle = ReservationHandle::new(Decimal::ONE, Vec::new(), Decimal::ZERO);
    slot.unwrap().set(handle);
    request.extensions_mut().insert(server);
    AxumSocketServe
        .serve(request, SocketAuth::Route, greeting())
        .await
}

// LiteLLM releases a socket's reservation once it closes, so the 101 leaves it with the socket
#[tokio::test]
async fn an_upgraded_socket_keeps_its_reservation_past_the_release_layer() {
    let releases = Arc::new(LayerReleases::default());
    let layer_tasks = TaskTracker::new();
    let release = BudgetReleaseLayer {
        releaser: Arc::clone(&releases),
        tasks: layer_tasks.clone(),
    };
    let app = Router::new()
        .route("/deepgram/listen", get(reserved_socket))
        .with_state(server_state())
        .layer(release);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut serving = JoinSet::new();
    serving.spawn(async move { axum::serve(listener, app).await.unwrap() });
    let (mut client, answer) = RawClient::upgrade(address, "/deepgram/listen", &[]).await;
    assert_eq!(answer.status, 101);
    assert_eq!(client.read_data().await.1, b"held");
    layer_tasks.close();
    timeout(Duration::from_secs(5), layer_tasks.wait())
        .await
        .unwrap();
    assert_eq!(releases.0.load(Ordering::SeqCst), 0);
}
