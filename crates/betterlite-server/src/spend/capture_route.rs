pub mod error;
pub mod handler;
pub mod query;

mod tests;

use axum::Router;
use axum::routing::get;

use self::handler::CaptureRateHandle;

pub const CAPTURE_RATE_PATH: &str = "/spend/capture_rate";

pub fn routes(handle: CaptureRateHandle) -> Router {
    Router::new()
        .route(CAPTURE_RATE_PATH, get(handler::capture_rate))
        .with_state(handle)
}
