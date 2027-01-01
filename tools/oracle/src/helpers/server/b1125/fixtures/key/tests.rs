#![cfg(test)]

use super::apply_limits;
use betterlite_postgres_fixture::error::FixtureError;
use std::net::Ipv4Addr;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::time::{Instant, timeout};
use tokio_postgres::Config;

#[tokio::test(start_paused = true)]
async fn stalled_key_setup_times_out() {
    // The TCP handshake succeeds, but the listener never answers the PostgreSQL startup message.
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut config = Config::new();
    config
        .hostaddr(address.ip())
        .port(address.port())
        .user("fixture");
    let budget = Duration::from_secs(3);
    let started = Instant::now();
    let result = timeout(Duration::from_secs(5), apply_limits(&config, 1, budget))
        .await
        .unwrap();
    assert!(matches!(result, Err(FixtureError::Timeout { duration, .. }) if duration == budget));
    assert!(started.elapsed() >= budget);
}

#[tokio::test]
async fn key_setup_keeps_connect_errors() {
    let missing_host = Config::new();
    let result = apply_limits(&missing_host, 1, Duration::from_secs(3)).await;
    assert!(matches!(result, Err(FixtureError::Connect(_))));
}
