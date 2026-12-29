use betterlite_sdk::router_completion::types::timeout;

// Keep the routing API's error type identical to the cause carried by the SDK.
pub type TimeoutError = timeout::TimeoutError;
