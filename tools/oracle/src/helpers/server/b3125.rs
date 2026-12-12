use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use betterlite_models::decisions::Json;
use betterlite_oracle_helper_api::{
    error::OrHelperError as _,
    helper::{Helper, HelperResult},
};
use betterlite_server_base::auth_context::testing::master_caller;
use betterlite_server_ops::prompt_cache_routes::fixtures::{Mode, routes};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use tokio::runtime::Builder;
use tower::ServiceExt as _;

#[derive(Deserialize)]
pub(crate) struct Input {
    mode: Mode,
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Option<String>,
}

#[derive(Serialize)]
struct Observation {
    status: u16,
    body: Option<Json>,
}

pub(crate) struct Op;
impl Helper for Op {
    type Input = Input;
    fn run(input: &Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .or_config_error()?;
        runtime.block_on(observe(input))
    }
}

async fn observe(input: &Input) -> HelperResult {
    let mut request = Request::builder()
        .method(input.method.as_str())
        .uri(&input.path)
        .extension(master_caller())
        .header("content-type", "application/json");
    for (name, value) in &input.headers {
        request = request.header(name, value);
    }
    let response = routes(input.mode)
        .oneshot(
            request
                .body(Body::from(input.body.clone().unwrap_or_default()))
                .or_config_error()?,
        )
        .await
        .or_config_error()?;
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 0x0010_0000)
        .await
        .or_config_error()?;
    let body = if status < 400 {
        Some(serde_json::from_slice(&bytes).or_config_error()?)
    } else {
        None
    };
    serde_json::to_value(Observation { status, body }).or_config_error()
}
