use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::routing::post;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_logging::spend_bodies::session::SpendTimestamp;
use betterlite_models::model_registration::JsonObject;
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_util::task::TaskTracker;

use crate::alerting::runtime::AlertRuntime;
use crate::alerting::runtime::options::RuntimeOptions;
use crate::app::callbacks::alerting::spend::SpendSender;
use crate::routes::tests::{empty_config, state_for};
use crate::spend::callbacks::ports::CallbackSpend;

pub(super) fn callback_spend(kwargs: &JsonObject) -> CallbackSpend<'_> {
    let stamp = SpendTimestamp::Aware(DateTime::<Utc>::UNIX_EPOCH.fixed_offset());
    CallbackSpend {
        kwargs,
        response: None,
        response_names: &[],
        realtime_names: &[],
        response_cost: Decimal::ONE,
        token: Some("hashed-key"),
        user_id: Some("u1"),
        end_user_id: None,
        team_id: None,
        org_id: None,
        project_id: None,
        start_time: stamp,
        end_time: stamp,
    }
}

pub(super) fn alert_sender(url: String, destinations: Vec<AlertDestination>) -> SpendSender {
    let state = state_for(&empty_config());
    let environment = BTreeMap::from([("WEBHOOK_URL".to_owned(), url)]);
    let mut options = RuntimeOptions::standalone(
        Arc::new(environment),
        state.shared.http.clone(),
        Arc::new(|| 1.0_f64),
        TaskTracker::new(),
        Arc::clone(&state.shared.model_cost),
    );
    options.alerting = Some(destinations);
    SpendSender {
        runtime: Arc::new(AlertRuntime::new(options).unwrap()),
    }
}

pub(super) async fn webhook(servers: &mut JoinSet<()>) -> (String, mpsc::Receiver<Bytes>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let (bodies, received) = mpsc::channel(3);
    let service = Router::new().route(
        "/",
        post(move |body: Bytes| async move {
            bodies.send(body).await.unwrap();
        }),
    );
    servers.spawn(async move {
        axum::serve(listener, service).await.unwrap();
    });
    (url, received)
}
