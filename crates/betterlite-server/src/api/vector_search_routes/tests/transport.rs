use std::time::Duration;

use betterlite_core::api::vector_store_http_write::service::WriteTransport as _;
use tokio::sync::OnceCell;

use super::{Stores, empty_config, state_for};
use crate::api::vector_search_routes::sdk::{InvokeError, Pending};

#[tokio::test]
async fn pending_transport_timeout() {
    let state = state_for(&empty_config());
    let stores = Stores::new(&state, None).unwrap();
    let failure = OnceCell::new();
    let transport = Pending {
        server: &state,
        pool: &stores.clients,
        failure: &failure,
        studio_create: None,
        verify: None,
    };
    assert_eq!(
        transport.default_timeout(),
        state.shared.client.limits.read_timeout
    );
    assert!(!transport.default_timeout().is_zero());
}

#[tokio::test]
async fn tls_initialization_deadline() {
    let state = state_for(&empty_config());
    let stores = Stores::new(&state, None).unwrap();
    let failure = OnceCell::new();
    let transport = Pending {
        server: &state,
        pool: &stores.clients,
        failure: &failure,
        studio_create: None,
        verify: Some(false),
    };
    let permits = stores.clients.slots.acquire_many(2).await.unwrap();
    assert!(matches!(
        transport.select(Duration::from_millis(10)).await,
        Err(InvokeError::Deadline(_))
    ));
    drop(permits);
    transport.select(Duration::from_secs(5)).await.unwrap();
    let held = stores.clients.slots.acquire_many(2).await.unwrap();
    transport.select(Duration::from_millis(10)).await.unwrap();
    let verified = Pending {
        verify: Some(true),
        ..transport
    };
    assert!(matches!(
        verified.select(Duration::from_millis(10)).await,
        Err(InvokeError::Deadline(_))
    ));
    drop(held);
}
