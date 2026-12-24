#![cfg(test)]

use std::sync::Arc;

use betterlite_logging::passthrough_logging_state::response::UpstreamBodyText;
use betterlite_logging::passthrough_stream_lifecycle::ports::StreamJobKind;
use betterlite_logging::worker::Rejection;
use betterlite_models::decisions::Json;
use bytes::Bytes;
use rust_decimal::Decimal;
use uuid::Uuid;

use self::support::*;
use super::WebSocketRelayError;
use betterlite_logging::passthrough_stream_logging::types::EndpointType;
use betterlite_server_passthrough::passthrough::websocket::WebSocketState;

mod support;

include!("tests/accept.rs");
include!("tests/setup.rs");
include!("tests/client.rs");
include!("tests/upstream.rs");
include!("tests/vertex.rs");
include!("tests/close.rs");
include!("tests/success.rs");
include!("tests/fail.rs");
