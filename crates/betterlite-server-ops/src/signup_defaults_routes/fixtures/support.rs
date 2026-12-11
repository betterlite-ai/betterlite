#![cfg(test)]

use super::super::{routes::router, state::SignupState, testing::Fixture};
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_base::auth_context::testing::master_caller;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use std::path::PathBuf;
use std::sync::Arc;
use tower::ServiceExt as _;

pub(crate) fn state(fake: &Arc<Fixture>, enabled: bool) -> SignupState {
    let mut config = ProxyConfigState::new(PathBuf::from("unused"), enabled);
    config.replace_snapshot(&fake.config);
    SignupState {
        config: Arc::new(config),
        references: Some(Arc::<Fixture>::clone(fake)),
        budgets: Arc::<Fixture>::clone(fake),
        database: Some(Arc::<Fixture>::clone(fake)),
        runtime: Arc::<Fixture>::clone(fake),
        audit: Arc::<Fixture>::clone(fake),
    }
}

pub(crate) async fn send(
    fake: &Arc<Fixture>,
    state: SignupState,
    path: &str,
    body: Option<&str>,
) -> (u16, JsonValue) {
    let request = Request::builder()
        .method(if body.is_some() { "PATCH" } else { "GET" })
        .uri(path)
        .extension(master_caller())
        .body(Body::from(body.unwrap_or_default().to_owned()))
        .unwrap();
    let response = router(state, Arc::<Fixture>::clone(fake))
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 0x0010_0000).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}
